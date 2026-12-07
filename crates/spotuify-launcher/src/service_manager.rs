use std::path::Path;
use std::process::Command;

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

    pub(crate) async fn restart_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> anyhow::Result<()> {
        let (program, args) = match self {
            Self::SystemdUser { unit } => (
                "systemctl",
                vec!["--user".to_string(), "restart".to_string(), unit.clone()],
            ),
            Self::SystemdSystem { unit } => {
                anyhow::bail!("a system unit needs root; run `sudo systemctl restart {unit}`")
            }
            Self::Launchd { label } => (
                "launchctl",
                vec![
                    "kickstart".to_string(),
                    "-k".to_string(),
                    launchd_target(label)?,
                ],
            ),
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn()?;
        let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(result) => result?,
            Err(_) => {
                anyhow::bail!(
                    "`{program} {}` timed out after {}s",
                    args.join(" "),
                    timeout.as_secs()
                );
            }
        };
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

pub(crate) fn service_owning(pid: u32) -> Option<ServiceOwner> {
    if cfg!(target_os = "linux") {
        systemd_owner(pid)
    } else if cfg!(target_os = "macos") {
        launchd_owner(pid)
    } else {
        None
    }
}

pub(crate) fn service_restart_runs(owner: &ServiceOwner, current_exe: &Path) -> Option<bool> {
    let program = configured_executable(owner)?;
    if !program.is_absolute() {
        return None;
    }
    let service_binary = std::fs::canonicalize(program).ok()?;
    let current_binary = std::fs::canonicalize(current_exe).ok()?;
    Some(service_binary == current_binary)
}

fn configured_executable(owner: &ServiceOwner) -> Option<std::path::PathBuf> {
    match owner {
        ServiceOwner::SystemdUser { unit } => systemd_configured_executable(unit, true),
        ServiceOwner::SystemdSystem { unit } => systemd_configured_executable(unit, false),
        ServiceOwner::Launchd { label } => launchd_configured_executable(label),
    }
}

fn systemd_configured_executable(unit: &str, user: bool) -> Option<std::path::PathBuf> {
    let mut command = Command::new("systemctl");
    if user {
        command.arg("--user");
    }
    let output = command
        .args(["show", "--property=ExecStart", "--value", unit])
        .output()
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

fn launchd_configured_executable(label: &str) -> Option<std::path::PathBuf> {
    let target = launchd_target(label).ok()?;
    let output = Command::new("launchctl")
        .args(["print", &target])
        .output()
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

fn systemd_owner(pid: u32) -> Option<ServiceOwner> {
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
                exec_started_by_systemd(&environ, pid) || systemd_main_pid(&owner) == Some(pid)
            }
        }
        Err(_) => systemd_main_pid(&owner) == Some(pid),
    };
    is_service.then_some(owner)
}

fn systemd_main_pid(owner: &ServiceOwner) -> Option<u32> {
    let mut command = Command::new("systemctl");
    let unit = match owner {
        ServiceOwner::SystemdUser { unit } => {
            command.arg("--user");
            unit
        }
        ServiceOwner::SystemdSystem { unit } => unit,
        ServiceOwner::Launchd { .. } => return None,
    };
    let output = command
        .args(["show", "--property=MainPID", "--value", unit])
        .output()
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

fn launchd_owner(pid: u32) -> Option<ServiceOwner> {
    let output = Command::new("launchctl").arg("list").output().ok()?;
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

fn current_uid() -> anyhow::Result<u32> {
    let output = Command::new("id").arg("-u").output()?;
    if !output.status.success() {
        anyhow::bail!("failed to resolve current uid with `id -u`");
    }
    let uid = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()?;
    Ok(uid)
}

fn launchd_target(label: &str) -> anyhow::Result<String> {
    let uid = current_uid()?;
    let gui = format!("gui/{uid}/{label}");
    let gui_loaded = Command::new("launchctl")
        .args(["print", &gui])
        .output()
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
