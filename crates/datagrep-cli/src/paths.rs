use std::path::PathBuf;

pub const CONFIG_DIR_ENV: &str = "DATAGREP_CONFIG_DIR";

pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(CONFIG_DIR_ENV) {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("datagrep");
        }
    }
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("datagrep");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".config").join("datagrep");
        }
    }
    PathBuf::from(".datagrep")
}

pub fn profiles_db_path() -> PathBuf {
    pick_store(config_dir().join("profiles.db"), app_profiles_db_path())
}

/// The store the desktop app keeps: `profiles.sqlite` in `DATAGREP_CONFIG_DIR`, else in the macOS app's support folder.
fn app_profiles_db_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var(CONFIG_DIR_ENV) {
        return Some(PathBuf::from(dir).join("profiles.sqlite"));
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/datagrep/profiles.sqlite"))
}

/// A CLI store that already exists keeps its profiles; otherwise the app's store is shared when there is one.
fn pick_store(own: PathBuf, app: Option<PathBuf>) -> PathBuf {
    match app {
        Some(app) if !own.exists() && app.exists() => app,
        _ => own,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins() {
        // SAFETY: test-only env mutation, restored before returning.
        unsafe { std::env::set_var(CONFIG_DIR_ENV, "/tmp/datagrep-test-config") };
        assert_eq!(config_dir(), PathBuf::from("/tmp/datagrep-test-config"));
        assert_eq!(
            app_profiles_db_path(),
            Some(PathBuf::from("/tmp/datagrep-test-config/profiles.sqlite"))
        );
        unsafe { std::env::remove_var(CONFIG_DIR_ENV) };
    }

    #[test]
    fn the_app_store_is_shared_only_when_the_cli_has_none_of_its_own() {
        let dir = std::env::temp_dir().join(format!("datagrep-pick-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let own = dir.join("profiles.db");
        let app = dir.join("profiles.sqlite");

        assert_eq!(
            pick_store(own.clone(), Some(app.clone())),
            own,
            "neither exists"
        );
        std::fs::write(&app, b"").unwrap();
        assert_eq!(
            pick_store(own.clone(), Some(app.clone())),
            app,
            "only the app's"
        );
        assert_eq!(
            pick_store(own.clone(), None),
            own,
            "no app store on this platform"
        );
        std::fs::write(&own, b"").unwrap();
        assert_eq!(
            pick_store(own.clone(), Some(app.clone())),
            own,
            "both: the CLI keeps its own"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
