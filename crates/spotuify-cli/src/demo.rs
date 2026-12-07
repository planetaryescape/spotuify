use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;
use spotuify_protocol::{paths, OutputFormat};

pub const DEMO_INSTANCE: &str = "spotuify-demo";
const DEMO_ACTIVE_MARKER: &str = "demo-active";

const OVERRIDE_ENV_VARS: &[&str] = &[
    "SPOTUIFY_SOCKET",
    "SPOTUIFY_RUNTIME_DIR",
    "SPOTUIFY_DATA_DIR",
    "SPOTUIFY_CONFIG_DIR",
    "SPOTUIFY_CACHE_DIR",
    "SPOTUIFY_LOG_DIR",
    "SPOTUIFY_CACHE_DB",
    "SPOTUIFY_SEARCH_INDEX",
    "SPOTUIFY_ANALYTICS_DB",
    "SPOTUIFY_PID_FILE",
    "SPOTUIFY_CONFIG",
    "SPOTUIFY_FAKE_SPOTIFY_API_BASE",
    "SPOTUIFY_USE_FIRST_PARTY",
];

#[derive(Debug, Serialize)]
pub struct DemoStatusReport {
    pub active: bool,
    pub instance: String,
    pub marker: String,
    pub socket: String,
    pub daemon_running: bool,
    pub pid: Option<u32>,
}

pub fn active_marker_path() -> PathBuf {
    let base = dirs_config_root();
    base.join("spotuify").join(DEMO_ACTIVE_MARKER)
}

fn dirs_config_root() -> PathBuf {
    if let Some(path) = std::env::var_os("SPOTUIFY_DEMO_MARKER_DIR") {
        return PathBuf::from(path);
    }
    let current = paths::config_dir();
    current
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn is_active() -> bool {
    active_marker_path().exists()
}

pub fn is_demo_owned_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name == DEMO_INSTANCE
                || name
                    .strip_prefix(DEMO_INSTANCE)
                    .is_some_and(|rest| rest.starts_with('-') && rest.len() > 1)
        })
}

pub fn prepare_environment() {
    for key in OVERRIDE_ENV_VARS {
        std::env::remove_var(key);
    }
    std::env::set_var("SPOTUIFY_INSTANCE", DEMO_INSTANCE);
    std::env::set_var("SPOTUIFY_FAKE_SPOTIFY", "1");
    if std::env::var_os("SPOTUIFY_FAKE_DATASET").is_none() {
        std::env::set_var("SPOTUIFY_FAKE_DATASET", "spotify-compatibility");
    }
}

pub fn apply_active_environment_if_unscoped() -> bool {
    let explicitly_scoped = std::env::var_os("SPOTUIFY_INSTANCE").is_some()
        || std::env::var_os("SPOTUIFY_FAKE_SPOTIFY").is_some()
        || OVERRIDE_ENV_VARS
            .iter()
            .any(|key| *key != "SPOTUIFY_USE_FIRST_PARTY" && std::env::var_os(key).is_some());
    if explicitly_scoped || !is_active() {
        return false;
    }
    prepare_environment();
    true
}

pub fn write_active_marker() -> Result<()> {
    let path = active_marker_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{DEMO_INSTANCE}\n"))?;
    Ok(())
}

pub fn remove_active_marker() -> Result<()> {
    match std::fs::remove_file(active_marker_path()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn verify_demo_paths() -> Result<()> {
    let runtime = paths::runtime_dir();
    if !is_demo_owned_dir(&runtime) {
        anyhow::bail!(
            "refusing to run demo against non-demo runtime directory `{}`",
            runtime.display()
        );
    }
    Ok(())
}

pub async fn start_demo_daemon() -> Result<()> {
    prepare_environment();
    verify_demo_paths()?;
    paths::secure_current_instance_dirs()?;
    spotuify_launcher::ensure_daemon_running().await?;
    write_active_marker()?;
    Ok(())
}

pub async fn exit_demo() -> Result<()> {
    prepare_environment();
    verify_demo_paths()?;
    spotuify_launcher::stop_daemon().await?;
    remove_active_marker()?;
    println!("Demo mode exited.");
    Ok(())
}

pub async fn reset_demo() -> Result<()> {
    prepare_environment();
    verify_demo_paths()?;
    spotuify_launcher::stop_daemon().await?;
    for dir in [
        paths::runtime_dir(),
        paths::data_dir(),
        paths::cache_dir(),
        paths::config_dir(),
        paths::log_dir(),
    ] {
        if is_demo_owned_dir(&dir) {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    remove_active_marker()?;
    println!("Demo profile `{DEMO_INSTANCE}` reset.");
    Ok(())
}

pub async fn print_demo_status(format: OutputFormat) -> Result<()> {
    let active = is_active();
    let marker = active_marker_path();
    prepare_environment();
    let daemon = spotuify_launcher::daemon_status().await?;
    let report = DemoStatusReport {
        active,
        instance: DEMO_INSTANCE.to_string(),
        marker: marker.display().to_string(),
        socket: paths::socket_path().display().to_string(),
        daemon_running: daemon.running,
        pid: daemon.daemon_pid,
    };
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&report)?);
        }
        OutputFormat::Ids => {
            println!("{}", report.instance);
        }
        OutputFormat::Csv => {
            println!("active,instance,daemon_running,pid,socket,marker");
            let active_str = report.active.to_string();
            let running_str = report.daemon_running.to_string();
            let pid_str = report.pid.map(|p| p.to_string()).unwrap_or_default();
            println!(
                "{}",
                crate::output::csv_row(&[
                    &active_str,
                    &report.instance,
                    &running_str,
                    &pid_str,
                    &report.socket,
                    &report.marker,
                ])
            );
        }
        OutputFormat::Table => {
            println!("active: {}", report.active);
            println!("instance: {}", report.instance);
            println!("marker: {}", report.marker);
            println!("socket: {}", report.socket);
            println!("daemon_running: {}", report.daemon_running);
            if let Some(pid) = report.pid {
                println!("pid: {pid}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn demo_marker_activates_unscoped_environment_only() {
        let _g = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("SPOTUIFY_DEMO_MARKER_DIR", tmp.path());
        for key in [
            "SPOTUIFY_INSTANCE",
            "SPOTUIFY_SOCKET",
            "SPOTUIFY_DATA_DIR",
            "SPOTUIFY_CONFIG_DIR",
            "SPOTUIFY_CACHE_DIR",
            "SPOTUIFY_RUNTIME_DIR",
            "SPOTUIFY_LOG_DIR",
            "SPOTUIFY_FAKE_SPOTIFY",
            "SPOTUIFY_FAKE_DATASET",
        ] {
            std::env::remove_var(key);
        }

        assert!(!apply_active_environment_if_unscoped());
        write_active_marker().expect("write marker");
        assert!(is_active());
        assert!(apply_active_environment_if_unscoped());
        assert_eq!(
            std::env::var("SPOTUIFY_INSTANCE").as_deref(),
            Ok(DEMO_INSTANCE)
        );
        assert_eq!(std::env::var("SPOTUIFY_FAKE_SPOTIFY").as_deref(), Ok("1"));

        std::env::remove_var("SPOTUIFY_INSTANCE");
        std::env::remove_var("SPOTUIFY_FAKE_SPOTIFY");
        std::env::set_var("SPOTUIFY_CONFIG_DIR", tmp.path());
        assert!(!apply_active_environment_if_unscoped());
        std::env::remove_var("SPOTUIFY_CONFIG_DIR");

        std::env::set_var("SPOTUIFY_INSTANCE", "custom-instance");
        assert!(!apply_active_environment_if_unscoped());
        assert_eq!(
            std::env::var("SPOTUIFY_INSTANCE").as_deref(),
            Ok("custom-instance")
        );

        remove_active_marker().expect("remove marker");
        assert!(!is_active());
        for key in [
            "SPOTUIFY_DEMO_MARKER_DIR",
            "SPOTUIFY_INSTANCE",
            "SPOTUIFY_FAKE_SPOTIFY",
            "SPOTUIFY_FAKE_DATASET",
        ] {
            std::env::remove_var(key);
        }
    }

    #[test]
    fn prepare_environment_clears_inherited_overrides_and_validates_owned_dirs() {
        let _g = ENV_LOCK.lock().expect("env lock");
        std::env::set_var("SPOTUIFY_SOCKET", "/tmp/live-prod.sock");
        std::env::set_var("SPOTUIFY_RUNTIME_DIR", "/tmp/live-prod-runtime");
        std::env::set_var("SPOTUIFY_CACHE_DB", "/tmp/live-prod-cache.sqlite3");
        std::env::set_var("SPOTUIFY_PID_FILE", "/tmp/live-prod.pid");
        std::env::set_var("SPOTUIFY_FAKE_SPOTIFY_API_BASE", "http://127.0.0.1:9999");

        prepare_environment();

        assert!(std::env::var_os("SPOTUIFY_SOCKET").is_none());
        assert!(std::env::var_os("SPOTUIFY_RUNTIME_DIR").is_none());
        assert!(std::env::var_os("SPOTUIFY_CACHE_DB").is_none());
        assert!(std::env::var_os("SPOTUIFY_PID_FILE").is_none());
        assert!(std::env::var_os("SPOTUIFY_FAKE_SPOTIFY_API_BASE").is_none());
        assert_eq!(
            std::env::var("SPOTUIFY_INSTANCE").as_deref(),
            Ok(DEMO_INSTANCE)
        );
        assert!(is_demo_owned_dir(Path::new("/tmp/spotuify-demo")));
        assert!(is_demo_owned_dir(Path::new("/tmp/spotuify-demo-1000")));
        assert!(!is_demo_owned_dir(Path::new("/tmp/spotuify")));
        assert!(!is_demo_owned_dir(Path::new("/tmp/spotuify-dev")));
        assert!(!is_demo_owned_dir(Path::new("/tmp/spotuify-demo-")));

        for key in [
            "SPOTUIFY_INSTANCE",
            "SPOTUIFY_FAKE_SPOTIFY",
            "SPOTUIFY_FAKE_DATASET",
        ] {
            std::env::remove_var(key);
        }
    }
}
