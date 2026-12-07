use std::path::Path;
use std::process::Output;
use std::time::Duration;

const SERVICE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

async fn run_bounded_output(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> anyhow::Result<Output> {
    use tokio::io::AsyncReadExt as _;

    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let wait_and_read = async {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let read_stdout = async {
            if let Some(ref mut pipe) = stdout_pipe {
                pipe.read_to_end(&mut stdout).await?;
            }
            std::io::Result::Ok(())
        };
        let read_stderr = async {
            if let Some(ref mut pipe) = stderr_pipe {
                pipe.read_to_end(&mut stderr).await?;
            }
            std::io::Result::Ok(())
        };
        let (status_res, out_res, err_res) = tokio::join!(child.wait(), read_stdout, read_stderr);
        let status = status_res?;
        out_res?;
        err_res?;
        std::io::Result::Ok(Output {
            status,
            stdout,
            stderr,
        })
    };
    match tokio::time::timeout(timeout, wait_and_read).await {
        Ok(result) => Ok(result?),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!(
                "`{program} {}` timed out after {}s",
                args.join(" "),
                timeout.as_secs()
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServiceOwner {
    SystemdUser { unit: String },
    SystemdSystem { unit: String },
    Launchd { label: String },
}

impl ServiceOwner {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::SystemdUser { unit } => format!("systemd user unit {unit}"),
            Self::SystemdSystem { unit } => format!("systemd unit {unit}"),
            Self::Launchd { label } => format!("launchd job {label}"),
        }
    }

    pub(crate) async fn restart_with_timeout(&self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        let (program, args) = match self {
            Self::SystemdUser { unit } => (
                "systemctl",
                vec!["--user".to_string(), "restart".to_string(), unit.clone()],
            ),
            Self::SystemdSystem { unit } => {
                anyhow::bail!("a system unit needs root; run `sudo systemctl restart {unit}`")
            }
            Self::Launchd { label } => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                (
                    "launchctl",
                    vec![
                        "kickstart".to_string(),
                        "-k".to_string(),
                        launchd_target(label, remaining).await?,
                    ],
                )
            }
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let output = run_bounded_output(program, &args, remaining).await?;
        if output.status.success() {
            return Ok(());
        }
        anyhow::bail!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
}

pub(crate) async fn service_owning(pid: u32) -> Option<ServiceOwner> {
    if cfg!(target_os = "linux") {
        systemd_owner(pid).await
    } else if cfg!(target_os = "macos") {
        launchd_owner(pid).await
    } else {
        None
    }
}

pub(crate) async fn service_restart_runs(owner: &ServiceOwner, current_exe: &Path) -> Option<bool> {
    let program = configured_executable(owner).await?;
    if !program.is_absolute() {
        return None;
    }
    let service_binary = std::fs::canonicalize(program).ok()?;
    let current_binary = std::fs::canonicalize(current_exe).ok()?;
    Some(service_binary == current_binary)
}

async fn configured_executable(owner: &ServiceOwner) -> Option<std::path::PathBuf> {
    match owner {
        ServiceOwner::SystemdUser { unit } => systemd_configured_executable(unit, true).await,
        ServiceOwner::SystemdSystem { unit } => systemd_configured_executable(unit, false).await,
        ServiceOwner::Launchd { label } => launchd_configured_executable(label).await,
    }
}

async fn systemd_configured_executable(unit: &str, user: bool) -> Option<std::path::PathBuf> {
    let mut args = Vec::new();
    if user {
        args.push("--user".to_string());
    }
    args.extend([
        "show".to_string(),
        "--property=ExecStart".to_string(),
        "--value".to_string(),
        unit.to_string(),
    ]);
    let output = run_bounded_output("systemctl", &args, SERVICE_DISCOVERY_TIMEOUT)
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    systemd_exec_start_path(&String::from_utf8_lossy(&output.stdout))
}

fn systemd_exec_start_path(raw: &str) -> Option<std::path::PathBuf> {
    let marker = "path=";
    let start = raw.find(marker)? + marker.len();
    let rest = &raw[start..];
    let end = rest.find(';').unwrap_or(rest.len());
    let path = rest[..end].trim();
    (!path.is_empty()).then(|| std::path::PathBuf::from(path))
}

async fn launchd_configured_executable(label: &str) -> Option<std::path::PathBuf> {
    let target = launchd_target(label, SERVICE_DISCOVERY_TIMEOUT)
        .await
        .ok()?;
    let args = vec!["print".to_string(), target];
    let output = run_bounded_output("launchctl", &args, SERVICE_DISCOVERY_TIMEOUT)
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    launchd_program_path(&String::from_utf8_lossy(&output.stdout))
}

fn launchd_program_path(output: &str) -> Option<std::path::PathBuf> {
    output.lines().find_map(|line| {
        let trimmed = line.trim();
        let value = trimmed.strip_prefix("program = ")?.trim();
        (!value.is_empty()).then(|| std::path::PathBuf::from(value))
    })
}

async fn systemd_owner(pid: u32) -> Option<ServiceOwner> {
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let owner = systemd_unit_from_cgroup(&cgroup)?;
    let is_service = match std::fs::read(format!("/proc/{pid}/environ")) {
        Ok(environ) => {
            if environ
                .split(|byte| *byte == 0)
                .any(|entry| entry.starts_with(b"SPOTUIFY_DAEMON_CLIENT_AUTOSTART="))
            {
                false
            } else {
                exec_started_by_systemd(&environ, pid)
                    || systemd_main_pid(&owner).await == Some(pid)
            }
        }
        Err(_) => systemd_main_pid(&owner).await == Some(pid),
    };
    is_service.then_some(owner)
}

async fn systemd_main_pid(owner: &ServiceOwner) -> Option<u32> {
    let mut args = Vec::new();
    let unit = match owner {
        ServiceOwner::SystemdUser { unit } => {
            args.push("--user".to_string());
            unit
        }
        ServiceOwner::SystemdSystem { unit } => unit,
        ServiceOwner::Launchd { .. } => return None,
    };
    args.extend([
        "show".to_string(),
        "--property=MainPID".to_string(),
        "--value".to_string(),
        unit.to_string(),
    ]);
    let output = run_bounded_output("systemctl", &args, SERVICE_DISCOVERY_TIMEOUT)
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn exec_started_by_systemd(environ: &[u8], pid: u32) -> bool {
    let mut exec_pid = None;
    for entry in environ.split(|byte| *byte == 0) {
        if entry.starts_with(b"SPOTUIFY_DAEMON_CLIENT_AUTOSTART=") {
            return false;
        }
        if let Some(value) = entry.strip_prefix(b"SYSTEMD_EXEC_PID=") {
            exec_pid = std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.parse::<u32>().ok());
        }
    }
    exec_pid == Some(pid)
}

fn systemd_unit_from_cgroup(cgroup: &str) -> Option<ServiceOwner> {
    cgroup.lines().find_map(|line| {
        let path = line.splitn(3, ':').nth(2)?;
        let unit = path.rsplit('/').next()?;
        if !unit.ends_with(".service") {
            return None;
        }
        let unit = unit.to_string();
        let under_user_manager = path
            .split('/')
            .any(|part| part.starts_with("user@") && part.ends_with(".service"));
        Some(if under_user_manager {
            ServiceOwner::SystemdUser { unit }
        } else {
            ServiceOwner::SystemdSystem { unit }
        })
    })
}

async fn launchd_owner(pid: u32) -> Option<ServiceOwner> {
    let args = vec!["list".to_string()];
    let output = run_bounded_output("launchctl", &args, SERVICE_DISCOVERY_TIMEOUT)
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    launchd_label_for_pid(&String::from_utf8_lossy(&output.stdout), pid)
        .map(|label| ServiceOwner::Launchd { label })
}

fn launchd_label_for_pid(list: &str, pid: u32) -> Option<String> {
    list.lines().skip(1).find_map(|line| {
        let mut fields = line.split('\t');
        let job_pid = fields.next()?.trim().parse::<u32>().ok()?;
        let _last_exit = fields.next()?;
        let label = fields.next()?.trim();
        (job_pid == pid && !label.is_empty()).then(|| label.to_string())
    })
}

async fn current_uid(timeout: Duration) -> anyhow::Result<u32> {
    let args = vec!["-u".to_string()];
    let output = run_bounded_output("id", &args, timeout).await?;
    if !output.status.success() {
        anyhow::bail!("failed to resolve current uid with `id -u`");
    }
    let uid = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()?;
    Ok(uid)
}

async fn launchd_target(label: &str, timeout: Duration) -> anyhow::Result<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let uid = current_uid(timeout).await?;
    let gui = format!("gui/{uid}/{label}");
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let args = vec!["print".to_string(), gui.clone()];
    let gui_loaded = run_bounded_output("launchctl", &args, remaining)
        .await
        .is_ok_and(|output| output.status.success());
    Ok(if gui_loaded {
        gui
    } else {
        format!("user/{uid}/{label}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_process_systemd_exec_started_counts_as_the_service() {
        let service = b"PATH=/bin\0SYSTEMD_EXEC_PID=4242\0INVOCATION_ID=abc\0";
        let shell_child = b"SYSTEMD_EXEC_PID=100\0INVOCATION_ID=abc\0";
        let client_spawned = b"SYSTEMD_EXEC_PID=4242\0SPOTUIFY_DAEMON_CLIENT_AUTOSTART=1\0";

        assert!(exec_started_by_systemd(service, 4242));
        assert!(!exec_started_by_systemd(shell_child, 4242));
        assert!(!exec_started_by_systemd(client_spawned, 4242));
        assert!(!exec_started_by_systemd(b"PATH=/bin\0", 4242));
    }

    #[test]
    fn cgroup_names_the_unit_and_its_manager() {
        assert_eq!(
            systemd_unit_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/spotuify-daemon.service\n"
            ),
            Some(ServiceOwner::SystemdUser {
                unit: "spotuify-daemon.service".into()
            })
        );
        assert_eq!(
            systemd_unit_from_cgroup("0::/system.slice/spotuify.service\n"),
            Some(ServiceOwner::SystemdSystem {
                unit: "spotuify.service".into()
            })
        );
        assert_eq!(
            systemd_unit_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-term.scope\n"
            ),
            None
        );
    }

    #[test]
    fn launchctl_list_maps_a_running_pid_to_its_label() {
        let list = "PID\tStatus\tLabel\n-\t0\tcom.bhekanik.other\n83611\t0\tcom.bhekanik.spotuify.daemon\n";

        assert_eq!(
            launchd_label_for_pid(list, 83611),
            Some("com.bhekanik.spotuify.daemon".into())
        );
        assert_eq!(launchd_label_for_pid(list, 9999), None);
    }

    #[test]
    fn configured_executable_parsers_extract_paths() {
        assert_eq!(
            systemd_exec_start_path(
                "{ path=/usr/local/bin/spotuify ; argv[]=/usr/local/bin/spotuify daemon start ; ignore_errors=no }"
            ),
            Some(std::path::PathBuf::from("/usr/local/bin/spotuify"))
        );
        assert_eq!(
            launchd_program_path(
                "gui/501/com.bhekanik.spotuify = {\n\tstate = running\n\tprogram = /opt/homebrew/bin/spotuify\n}\n"
            ),
            Some(std::path::PathBuf::from("/opt/homebrew/bin/spotuify"))
        );
    }
}
