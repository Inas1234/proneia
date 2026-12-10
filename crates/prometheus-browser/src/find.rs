//! Finding a Chromium-based browser: the `[browser] path` setting, then
//! `$PROMETHEUS_BROWSER`, then the usual install locations and `PATH`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Env var naming the browser binary; wins over the search, not over config.
pub const BROWSER_ENV: &str = "PROMETHEUS_BROWSER";

/// The browser to drive, or a message saying what was tried and how to fix it.
pub fn find_browser(config_path: Option<&str>) -> Result<PathBuf, String> {
    find_in(
        config_path,
        std::env::var(BROWSER_ENV).ok(),
        &install_locations(),
        std::env::var_os("PATH"),
    )
}

/// [`find_browser`] with its inputs spelled out, for tests.
pub fn find_in(
    config_path: Option<&str>,
    env_path: Option<String>,
    candidates: &[PathBuf],
    path_var: Option<OsString>,
) -> Result<PathBuf, String> {
    for (what, p) in [
        ("[browser] path", config_path.map(str::to_owned)),
        (BROWSER_ENV, env_path),
    ] {
        let Some(p) = p.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()) else {
            continue;
        };
        let pb = PathBuf::from(&p);
        if pb.is_file() {
            return Ok(pb);
        }
        if let Some(found) = path_var.as_ref().and_then(|pv| on_path(pv, &[p.as_str()])) {
            return Ok(found);
        }
        return Err(format!("{what} is set to `{p}`, but no such file exists"));
    }
    if let Some(found) = candidates.iter().find(|c| c.is_file()) {
        return Ok(found.clone());
    }
    if let Some(found) = path_var.as_ref().and_then(|pv| on_path(pv, PATH_NAMES)) {
        return Ok(found);
    }
    Err(format!(
        "no Chromium-based browser found (looked for Chrome, Chromium, Edge and Brave in the usual places and on PATH). \
         Install one, or set `[browser] path = \"...\"` in .prometheus/config.toml or the {BROWSER_ENV} environment variable"
    ))
}

/// Executable names searched on `PATH`, best first.
const PATH_NAMES: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "chrome",
    "microsoft-edge",
    "microsoft-edge-stable",
    "msedge",
    "brave-browser",
    "brave",
];

fn on_path(path_var: &OsString, names: &[&str]) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path_var).collect();
    for name in names {
        for dir in &dirs {
            for candidate in exe_names(name) {
                let p = dir.join(&candidate);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn exe_names(name: &str) -> Vec<String> {
    if cfg!(windows) && Path::new(name).extension().is_none() {
        vec![format!("{name}.exe"), name.to_owned()]
    } else {
        vec![name.to_owned()]
    }
}

/// Where the browsers install themselves on this OS, best first.
pub fn install_locations() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(windows) {
        let roots: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
            .iter()
            .filter_map(|v| std::env::var_os(v).map(PathBuf::from))
            .collect();
        for rel in [
            "Google/Chrome/Application/chrome.exe",
            "Chromium/Application/chrome.exe",
            "Microsoft/Edge/Application/msedge.exe",
            "BraveSoftware/Brave-Browser/Application/brave.exe",
        ] {
            out.extend(roots.iter().map(|r| join_all(r, rel)));
        }
    } else if cfg!(target_os = "macos") {
        let apps = [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "Brave Browser.app/Contents/MacOS/Brave Browser",
        ];
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join("Applications"));
        }
        for app in apps {
            out.extend(roots.iter().map(|r| r.join(app)));
        }
    } else {
        out.push(PathBuf::from("/snap/bin/chromium"));
    }
    out
}

/// `root` joined with each `/`-separated part, so separators stay native.
fn join_all(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(root.to_path_buf(), |p, part| p.join(part))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_found_says_how_to_fix_it() {
        let dir = tempfile::tempdir().unwrap();
        let err = find_in(
            None,
            None,
            &[dir.path().join("chrome.exe")],
            Some(dir.path().as_os_str().to_owned()),
        )
        .unwrap_err();
        assert!(err.contains("no Chromium-based browser found"), "{err}");
        assert!(err.contains("[browser] path"), "{err}");
        assert!(err.contains(BROWSER_ENV), "{err}");
    }

    #[test]
    fn configured_path_wins_and_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a-browser");
        let b = dir.path().join("b-browser");
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        let found = find_in(
            Some(a.to_str().unwrap()),
            Some(b.to_string_lossy().into()),
            std::slice::from_ref(&b),
            None,
        )
        .unwrap();
        assert_eq!(found, a);
        let found = find_in(None, Some(b.to_string_lossy().into()), &[], None).unwrap();
        assert_eq!(found, b);
        let err = find_in(Some("/nope/chrome"), None, std::slice::from_ref(&a), None).unwrap_err();
        assert!(
            err.contains("[browser] path is set to `/nope/chrome`"),
            "{err}"
        );
    }

    #[test]
    fn falls_back_to_install_locations_then_path() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("msedge.exe");
        std::fs::write(&installed, "").unwrap();
        assert_eq!(
            find_in(
                None,
                None,
                &[dir.path().join("missing"), installed.clone()],
                None
            )
            .unwrap(),
            installed
        );

        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let name = if cfg!(windows) {
            "chromium.exe"
        } else {
            "chromium"
        };
        std::fs::write(bin.join(name), "").unwrap();
        let found = find_in(None, None, &[], Some(bin.as_os_str().to_owned())).unwrap();
        assert_eq!(found, bin.join(name));
    }
}
