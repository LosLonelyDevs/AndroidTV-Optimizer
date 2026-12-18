//! Quick-install — auto-download the right build of a popular app for the
//! device's CPU ABI and sideload it.
//!
//! The catalog lives in `data/app-lists/quick-install.json` (never hard-coded
//! here). For GitHub/GitLab apps we fetch the latest release, hand the asset list
//! to the pure `engine::release_assets::select_asset` to pick the ABI-matched
//! `.apk`, download it with the same reqwest (rustls) client used for
//! platform-tools, and install it. These apps trip Play Protect, so the install
//! is wrapped to disable the verifier and always restore it afterward.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tauri::State;

use crate::adb::{parse_installed_packages_output, AdbDriver};
use crate::engine::{select_asset, ReleaseAsset};

use super::sideload::InstallApkResult;
use super::AppState;
use atv_optimizer_core::engine::install_outcome::{
    combine_streams, decode_install_error, install_succeeded,
};

/// One catalog entry. Mirrors `quick-install.json`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QuickApp {
    pub name: String,
    pub package: String,
    pub description: String,
    /// `github` | `gitlab` | `url`.
    pub source: String,
    /// `owner/name` for GitHub, `group/project` for GitLab. None for `url`.
    pub repo: Option<String>,
    /// Substring every candidate asset must contain (narrows multi-app releases).
    pub asset_match: Option<String>,
    /// Pin to a specific release tag instead of `latest`. Required for
    /// prerelease-only builds (GitHub's `releases/latest` never returns
    /// prereleases). GitHub-source only.
    #[serde(default)]
    pub tag: Option<String>,
    /// Direct `.apk` URL for `source: "url"`, or a last-resort link otherwise.
    pub fallback_url: Option<String>,
}

#[derive(Serialize)]
pub struct QuickAppRow {
    #[serde(flatten)]
    pub app: QuickApp,
    /// Already present on the device.
    pub installed: bool,
}

/// `list_quick_apps` — the catalog plus each app's installed state.
#[tauri::command]
pub async fn list_quick_apps(
    state: State<'_, AppState>,
    serial: String,
) -> Result<Vec<QuickAppRow>, String> {
    list_quick_apps_impl(state.inner(), &serial).await
}

pub async fn list_quick_apps_impl(
    state: &AppState,
    serial: &str,
) -> Result<Vec<QuickAppRow>, String> {
    let apps = super::loader::load_quick_apps();
    let adb = state.adb_snapshot().await;
    let installed: HashSet<String> = match adb.shell(serial, "pm list packages").await {
        Ok(o) => parse_installed_packages_output(&o.stdout)
            .into_iter()
            .collect(),
        Err(_) => HashSet::new(),
    };
    Ok(apps
        .into_iter()
        .map(|app| QuickAppRow {
            installed: installed.contains(&app.package),
            app,
        })
        .collect())
}

/// A reqwest client with a User-Agent — GitHub's API rejects requests without
/// one. rustls, matching `adb/install.rs`.
pub(crate) fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent("shield-optimizer")
        .build()
        .map_err(|e| format!("http client: {e}"))
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("GET {url}: {e}"))?
        .text()
        .await
        .map_err(|e| format!("read {url}: {e}"))
}

pub(crate) async fn fetch_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let bytes = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("GET {url}: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("download {url}: {e}"))?;
    Ok(bytes.to_vec())
}

// --- Minimal release-API shapes (reqwest has no json feature; parse via serde_json). ---

#[derive(Deserialize)]
struct GithubRelease {
    assets: Vec<GithubAsset>,
}
#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize)]
struct GitlabRelease {
    assets: GitlabAssets,
}
#[derive(Deserialize)]
struct GitlabAssets {
    links: Vec<GitlabLink>,
}
#[derive(Deserialize)]
struct GitlabLink {
    name: String,
    url: String,
    direct_asset_url: Option<String>,
}

/// GitHub release endpoint: a pinned tag when the catalog asks for one
/// (prereleases never surface via `latest`), otherwise the latest release.
fn github_release_endpoint(repo: &str, tag: Option<&str>) -> String {
    match tag {
        Some(t) => format!("https://api.github.com/repos/{repo}/releases/tags/{t}"),
        None => format!("https://api.github.com/repos/{repo}/releases/latest"),
    }
}

/// Resolve the download URL for `app` given the device's ABI list.
pub(crate) async fn resolve_url(
    client: &reqwest::Client,
    app: &QuickApp,
    abis: &[String],
) -> Result<String, String> {
    match app.source.as_str() {
        "url" => app
            .fallback_url
            .clone()
            .ok_or_else(|| format!("{} has no download URL", app.name)),
        "github" => {
            let repo = app
                .repo
                .as_deref()
                .ok_or_else(|| format!("{} is missing a repo", app.name))?;
            let body =
                fetch_text(client, &github_release_endpoint(repo, app.tag.as_deref())).await?;
            let release: GithubRelease = serde_json::from_str(&body)
                .map_err(|e| format!("parse GitHub release for {repo}: {e}"))?;
            let assets: Vec<ReleaseAsset> = release
                .assets
                .into_iter()
                .map(|a| ReleaseAsset {
                    name: a.name,
                    url: a.browser_download_url,
                })
                .collect();
            select_url(app, &assets, abis)
        }
        "gitlab" => {
            let repo = app
                .repo
                .as_deref()
                .ok_or_else(|| format!("{} is missing a repo", app.name))?;
            let enc = repo.replace('/', "%2F");
            let body = fetch_text(
                client,
                &format!("https://gitlab.com/api/v4/projects/{enc}/releases?per_page=1"),
            )
            .await?;
            let releases: Vec<GitlabRelease> = serde_json::from_str(&body)
                .map_err(|e| format!("parse GitLab releases for {repo}: {e}"))?;
            let first = releases
                .into_iter()
                .next()
                .ok_or_else(|| format!("no releases for {repo}"))?;
            let assets: Vec<ReleaseAsset> = first
                .assets
                .links
                .into_iter()
                .map(|l| ReleaseAsset {
                    name: l.name,
                    url: l.direct_asset_url.unwrap_or(l.url),
                })
                .collect();
            select_url(app, &assets, abis)
        }
        other => Err(format!("{}: unknown source {other:?}", app.name)),
    }
}

/// Run the pure selector, then fall back to the catalog's `fallback_url`.
fn select_url(app: &QuickApp, assets: &[ReleaseAsset], abis: &[String]) -> Result<String, String> {
    if let Some(found) = select_asset(assets, abis, app.asset_match.as_deref()) {
        return Ok(found.url.clone());
    }
    app.fallback_url.clone().ok_or_else(|| {
        format!(
            "No matching .apk in the latest {} release for this device's CPU ({}).",
            app.name,
            abis.join(", ")
        )
    })
}

/// Install an APK with Play Protect (package verifier) disabled, restoring the
/// prior verifier state afterward whether the install succeeds or fails. These
/// auto-downloaded apps are flagged by Play Protect, which otherwise blocks the
/// install.
pub(crate) async fn install_with_play_protect(
    adb: &std::sync::Arc<dyn AdbDriver>,
    serial: &str,
    apk_path: &str,
) -> (String, bool) {
    // Snapshot current verifier state so we can restore exactly.
    let prior = adb
        .shell(
            serial,
            "settings get global package_verifier_enable; \
             settings get global package_verifier_user_consent",
        )
        .await
        .map(|o| o.stdout)
        .unwrap_or_default();
    let mut lines = prior.lines();
    let prev_enable = lines.next().map(str::trim).unwrap_or("null").to_string();
    let prev_consent = lines.next().map(str::trim).unwrap_or("null").to_string();

    let _ = adb
        .shell(
            serial,
            "settings put global package_verifier_enable 0; \
             settings put global package_verifier_user_consent -1",
        )
        .await;

    let mut args = vec!["-s", serial, "install", "-r"];
    if adb.uses_host_server() {
        args.push("-g");
    }
    args.push(apk_path);
    let result = adb.raw_transfer(&args).await;

    // Restore — `null` means the key was unset, so delete it rather than write "null".
    let restore = |key: &str, val: &str| -> String {
        if val == "null" || val.is_empty() {
            format!("settings delete global {key}")
        } else {
            format!("settings put global {key} {val}")
        }
    };
    let _ = adb
        .shell(
            serial,
            &format!(
                "{}; {}",
                restore("package_verifier_enable", &prev_enable),
                restore("package_verifier_user_consent", &prev_consent)
            ),
        )
        .await;

    match result {
        Ok(out) => {
            let combined = combine_streams(&out.stdout, &out.stderr);
            let ok = install_succeeded(out.success(), &combined);
            (combined, ok)
        }
        Err(e) => (format!("adb install: {e}"), false),
    }
}

/// `install_quick_app` — resolve, download, and install the catalog app with
/// `package`.
#[tauri::command]
pub async fn install_quick_app(
    state: State<'_, AppState>,
    serial: String,
    package: String,
) -> Result<InstallApkResult, String> {
    let app = super::loader::load_quick_apps()
        .into_iter()
        .find(|a| a.package == package)
        .ok_or_else(|| format!("not in the quick-install catalog: {package}"))?;

    let adb = state.adb_snapshot().await;
    let abilist = adb
        .shell(&serial, "getprop ro.product.cpu.abilist")
        .await
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default();
    let abis: Vec<String> = abilist
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let client = http_client()?;
    let url = resolve_url(&client, &app, &abis).await?;
    let bytes = fetch_bytes(&client, &url).await?;

    // Stage to a temp file, install, then clean up regardless of outcome.
    let tmp = std::env::temp_dir().join(format!("shieldopt-quick-{package}.apk"));
    tokio::fs::write(&tmp, &bytes)
        .await
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    let tmp_str = tmp.display().to_string();

    let (message, ok) = install_with_play_protect(&adb, &serial, &tmp_str).await;
    let _ = tokio::fs::remove_file(&tmp).await;

    let hint = decode_install_error(&message);
    Ok(InstallApkResult {
        ok,
        path: format!("{} ({})", app.name, url),
        message,
        hint,
        package: None,
        downgraded: false,
        downgrade_blocked: false,
    })
}

const SHIZUKU_PKG: &str = "moe.shizuku.privileged.api";
const SHIZUKU_NEXT_APK: &str =
    "https://github.com/rushiranpise/Shizuku-Next/releases/latest/download/shizuku-next.apk";
const SHIZUKU_REPLACEMENT_REQUIRED: &str =
    "Another Shizuku version is installed. Press the setup button again to confirm replacement.";

/// Start Shizuku Next's service by exec'ing the native starter (`libshizuku.so`)
/// bundled in its APK — the same binary the app's own start script runs. It
/// only needs an ADB shell (uid 2000), which is exactly what we have, so none
/// of the on-device wireless-debugging pairing flow is required. That matters
/// on Shield: Android TV never exposes the pairing UI, so the in-app "start"
/// path is a dead end there.
///
/// The APK directory name carries a random hash that Android regenerates on
/// every app update, so resolve it at run time via `pm path`.
const SHIZUKU_START_CMD: &str = concat!(
    "p=$(pm path moe.shizuku.privileged.api | head -n1 | sed 's/^package://; s#/base.apk$##'); ",
    "d=$(ls \"$p/lib\" 2>/dev/null | head -n1); ",
    "if [ -n \"$d\" ] && [ -f \"$p/lib/$d/libshizuku.so\" ]; then \"$p/lib/$d/libshizuku.so\"; ",
    "else echo 'Native starter not found' >&2; exit 1; fi"
);

enum ShizukuInstall {
    Missing,
    Next,
    Other,
}

fn parse_shizuku_install(output: &str) -> Result<ShizukuInstall, String> {
    if output
        .lines()
        .any(|line| line.trim().strip_prefix("Unable to find package: ") == Some(SHIZUKU_PKG))
    {
        return Ok(ShizukuInstall::Missing);
    }

    // The fork uses the same package ID and appends -next to its versionName.
    let version = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("versionName="))
        .filter(|version| !version.is_empty())
        .ok_or_else(|| "Could not read the Shizuku package version on this device.".to_string())?;
    Ok(if version.ends_with("-next") {
        ShizukuInstall::Next
    } else {
        ShizukuInstall::Other
    })
}

async fn shizuku_install(adb: &dyn AdbDriver, serial: &str) -> Result<ShizukuInstall, String> {
    let out = adb
        .shell(serial, &format!("dumpsys package {SHIZUKU_PKG}"))
        .await
        .map_err(|e| format!("Check Shizuku Next installation: {e}"))?;
    parse_shizuku_install(&out.combined())
}

/// True when `shizuku_server` is live on the device — the ground truth for
/// "did it start", rather than trusting the starter's own chatter.
///
/// Polled, because the starter forks the server and exits before the child is
/// in the process table: checking once, immediately, loses that race and reports
/// a healthy start as a failure.
async fn shizuku_running(adb: &std::sync::Arc<dyn AdbDriver>, serial: &str) -> bool {
    for attempt in 0..6 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        if let Ok(o) = adb.shell(serial, "ps -A -o NAME").await {
            if o.stdout.lines().any(|line| line.trim() == "shizuku_server") {
                return true;
            }
        }
    }
    false
}

/// Whether Shizuku is installed on the device and whether its service is
/// currently live. Drives the Sideload tab's status dot without the user having
/// to press "Install / Start" just to find out.
#[derive(Serialize)]
pub struct ShizukuStatus {
    pub installed: bool,
    pub running: bool,
    pub other_installed: bool,
}

/// `shizuku_status` — cheap probe of Shizuku's install + service state. Single
/// shot (unlike `shizuku_running`'s post-start polling): the user asked "is it
/// up right now", not "did a start I just triggered take".
#[tauri::command]
pub async fn shizuku_status(
    state: State<'_, AppState>,
    serial: String,
) -> Result<ShizukuStatus, String> {
    let adb = state.adb_snapshot().await;
    let install = shizuku_install(adb.as_ref(), &serial).await?;
    let installed = matches!(install, ShizukuInstall::Next);
    let running = installed
        && adb
            .shell(&serial, "ps -A -o NAME")
            .await
            .map(|o| o.stdout.lines().any(|line| line.trim() == "shizuku_server"))
            .unwrap_or(false);
    Ok(ShizukuStatus {
        installed,
        running,
        other_installed: matches!(install, ShizukuInstall::Other),
    })
}

/// Install Shizuku Next if missing, then start its service.
#[tauri::command]
pub async fn setup_shizuku(
    state: State<'_, AppState>,
    serial: String,
    replace_existing: Option<bool>,
) -> Result<crate::commands::apps::ActionResult, String> {
    setup_shizuku_impl(state.inner(), &serial, replace_existing.unwrap_or(false)).await
}

pub async fn setup_shizuku_impl(
    state: &AppState,
    serial: &str,
    replace_existing: bool,
) -> Result<crate::commands::apps::ActionResult, String> {
    use crate::commands::apps::ActionResult;

    let adb = state.adb_snapshot().await;

    let install = shizuku_install(adb.as_ref(), serial).await?;
    if matches!(install, ShizukuInstall::Other) && !replace_existing {
        return Ok(ActionResult {
            ok: false,
            message: SHIZUKU_REPLACEMENT_REQUIRED.to_string(),
        });
    }

    let freshly_installed = if matches!(install, ShizukuInstall::Next) {
        false
    } else {
        let client = http_client()?;
        let bytes = fetch_bytes(&client, SHIZUKU_NEXT_APK).await?;
        let dir = crate::commands::files::private_temp_dir("shieldopt-shizuku-next")
            .await
            .map_err(|e| format!("Create temporary APK directory: {e}"))?;
        let tmp = dir.join("shizuku-next.apk");
        let result = async {
            tokio::fs::write(&tmp, &bytes)
                .await
                .map_err(|e| format!("write {}: {e}", tmp.display()))?;

            // Recheck after preparing the APK. Never remove a Next install
            // that appeared while the download was in progress.
            let current = shizuku_install(adb.as_ref(), serial).await?;
            if matches!(current, ShizukuInstall::Other) {
                if !replace_existing {
                    return Err(SHIZUKU_REPLACEMENT_REQUIRED.to_string());
                }
                let out = adb
                    .shell(serial, &format!("pm uninstall {SHIZUKU_PKG}"))
                    .await
                    .map_err(|e| format!("Uninstall existing Shizuku: {e}"))?;
                if !out.success() || !out.stdout.lines().any(|line| line.trim() == "Success") {
                    return Err(format!(
                        "Existing Shizuku uninstall failed: {}",
                        out.combined().trim()
                    ));
                }
            }
            if matches!(current, ShizukuInstall::Next) {
                return Ok(false);
            }
            let (message, ok) =
                install_with_play_protect(&adb, serial, &tmp.display().to_string()).await;
            if !ok {
                return Err(format!("Shizuku Next install failed: {}", message.trim()));
            }
            Ok(true)
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        let _ = tokio::fs::remove_dir(&dir).await;
        result?
    };

    let out = adb
        .shell(serial, SHIZUKU_START_CMD)
        .await
        .map_err(|e| format!("Start Shizuku Next: {e}"))?;

    if out.success() && shizuku_running(&adb, serial).await {
        let prefix = if freshly_installed {
            "Shizuku Next installed and started"
        } else {
            "Shizuku Next started"
        };
        return Ok(ActionResult {
            ok: true,
            message: format!(
                "{prefix}. The service runs until the TV reboots — press this again after a \
                 restart to bring it back."
            ),
        });
    }

    Ok(ActionResult {
        ok: false,
        message: format!("Shizuku Next didn't start: {}", out.combined().trim()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shizuku_next_is_distinguished_from_other_installs() {
        assert!(matches!(
            parse_shizuku_install("    versionName=14.0.46-beta-next\r\n").unwrap(),
            ShizukuInstall::Next
        ));
        assert!(matches!(
            parse_shizuku_install("    versionName=13.5.4").unwrap(),
            ShizukuInstall::Other
        ));
        assert!(matches!(
            parse_shizuku_install("Unable to find package: moe.shizuku.privileged.api").unwrap(),
            ShizukuInstall::Missing
        ));
        assert!(parse_shizuku_install("Permission Denial").is_err());
    }

    #[tokio::test]
    async fn quick_install_uses_supported_flags_for_the_selected_engine() {
        use crate::commands::test_support::{state_with, MockAdb};

        for native in [true, false] {
            let mock = MockAdb::default().on_raw(" install ", "Success\n");
            let mock = if native {
                mock.without_host_server()
            } else {
                mock
            };
            let log = mock.raw_log();
            let adb = state_with(mock).adb_snapshot().await;
            let (_, ok) = install_with_play_protect(&adb, "serial", "fixture.apk").await;
            assert!(ok);
            let expected = if native {
                "-s serial install -r fixture.apk"
            } else {
                "-s serial install -r -g fixture.apk"
            };
            assert_eq!(*log.lock().unwrap(), [expected]);
        }
    }

    #[test]
    fn obtainium_selects_the_official_universal_apk() {
        let app = super::super::loader::load_quick_apps()
            .into_iter()
            .find(|app| app.package == "dev.imranr.obtainium")
            .unwrap();
        let assets = [
            "app-arm64-v8a-fdroid-release.apk",
            "app-fdroid-release.apk",
            "app-arm64-v8a-release.apk",
            "app-release.apk",
        ]
        .map(|name| ReleaseAsset {
            name: name.into(),
            url: name.into(),
        });
        assert_eq!(app.repo.as_deref(), Some("ImranR98/Obtainium"));
        assert_eq!(
            select_url(&app, &assets, &["arm64-v8a".into()]).unwrap(),
            "app-release.apk"
        );
    }

    #[test]
    fn catalog_parses_and_has_known_apps() {
        let apps = super::super::loader::load_quick_apps();
        assert!(apps.len() >= 4, "quick-install catalog looks thin");
        assert!(apps
            .iter()
            .any(|a| a.package == "io.gh.reisxd.tizentube.cobalt"));
        assert!(apps.iter().any(|a| a.package == "dev.imranr.obtainium"));
        // Every entry needs a usable source.
        for a in &apps {
            match a.source.as_str() {
                "github" | "gitlab" => assert!(a.repo.is_some(), "{} needs a repo", a.name),
                "url" => assert!(a.fallback_url.is_some(), "{} needs a url", a.name),
                other => panic!("{} has unknown source {other:?}", a.name),
            }
        }
    }

    #[test]
    fn matvt_is_pinned_to_its_prerelease_tag() {
        // `releases/latest` never returns prereleases, so MATVT's v1.0.7-pre
        // must carry a pinned tag or the install would silently regress to the
        // older stable release.
        let apps = super::super::loader::load_quick_apps();
        let matvt = apps
            .iter()
            .find(|a| a.package == "io.github.virresh.matvt")
            .expect("MATVT in catalog");
        assert_eq!(matvt.tag.as_deref(), Some("v1.0.7-pre"));
        assert_eq!(matvt.asset_match.as_deref(), Some("pre2"));
    }

    #[test]
    fn github_endpoint_honors_pinned_tag() {
        assert_eq!(
            github_release_endpoint("virresh/matvt", Some("v1.0.7-pre")),
            "https://api.github.com/repos/virresh/matvt/releases/tags/v1.0.7-pre"
        );
        assert_eq!(
            github_release_endpoint("localsend/localsend", None),
            "https://api.github.com/repos/localsend/localsend/releases/latest"
        );
    }

    #[test]
    fn url_source_resolves_to_fallback() {
        let app = QuickApp {
            name: "AdGuard".into(),
            package: "com.adguard.android.tv".into(),
            description: String::new(),
            source: "url".into(),
            repo: None,
            asset_match: None,
            tag: None,
            fallback_url: Some("https://agrd.io/tvapk".into()),
        };
        let url = select_url(&app, &[], &["arm64-v8a".into()]);
        // url source doesn't go through select_url, but the fallback path must hold.
        assert_eq!(url.unwrap(), "https://agrd.io/tvapk");
    }

    #[tokio::test]
    async fn shizuku_starts_via_native_starter_when_already_installed() {
        use crate::commands::test_support::{state_with, MockAdb};
        let state = state_with(
            MockAdb::default()
                .on_shell(
                    "dumpsys package moe.shizuku.privileged.api",
                    "    versionName=14.0.46-next\n",
                )
                .on_shell("libshizuku.so", "info: shizuku_server pid is 1403")
                .on_shell("ps -A -o NAME", "system_server\nshizuku_server\n"),
        );
        let r = setup_shizuku_impl(&state, "serial", false).await.unwrap();
        assert!(r.ok, "should report success: {}", r.message);
        assert!(
            r.message.starts_with("Shizuku Next started"),
            "an existing install should read as started, not installed: {}",
            r.message
        );
    }

    #[tokio::test]
    async fn shizuku_fails_when_server_is_absent_from_process_table() {
        use crate::commands::test_support::{state_with, MockAdb};
        // Starter claims success, but no `shizuku_server` in `ps` — the process
        // table is the ground truth, so this must not report ok.
        let state = state_with(
            MockAdb::default()
                .on_shell(
                    "dumpsys package moe.shizuku.privileged.api",
                    "    versionName=14.0.46-next\n",
                )
                .on_shell("libshizuku.so", "info: starter begin")
                .on_shell("ps -A -o NAME", "system_server\n"),
        );
        let r = setup_shizuku_impl(&state, "serial", false).await.unwrap();
        assert!(!r.ok, "must not claim success without a running server");
    }

    #[tokio::test]
    async fn list_marks_installed() {
        use crate::commands::test_support::{state_with, MockAdb};
        let state = state_with(
            MockAdb::default()
                .on_shell("pm list packages", "package:io.gh.reisxd.tizentube.cobalt"),
        );
        let rows = list_quick_apps_impl(&state, "serial").await.unwrap();
        let tizentube = rows
            .iter()
            .find(|r| r.app.package == "io.gh.reisxd.tizentube.cobalt")
            .expect("TizenTube Cobalt in catalog");
        assert!(tizentube.installed, "TizenTube should read as installed");
        let flicky = rows
            .iter()
            .find(|r| r.app.package == "app.flicky")
            .expect("Flicky in catalog");
        assert!(!flicky.installed, "Flicky should read as not installed");
    }
}
