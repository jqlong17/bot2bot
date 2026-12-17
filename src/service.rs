use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::fs;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

use anyhow::{Result, bail};
use clap::{Args as ClapArgs, Subcommand, ValueEnum};
use serde_json::json;

use crate::runner::expand_tilde;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceMode {
    Worker,
    Hub,
}

impl ServiceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceMode::Worker => "worker",
            ServiceMode::Hub => "hub",
        }
    }
}

#[derive(ClapArgs, Debug, Clone)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub action: ServiceAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ServiceAction {
    /// Install and start a user-level bot2bot background service (launchd on macOS, systemd --user on Linux)
    Install(ServiceInstallArgs),
    /// Stop and remove an installed user-level bot2bot service
    Uninstall(ServiceUninstallArgs),
    /// Inspect status of installed user-level bot2bot service(s)
    Status(ServiceStatusArgs),
}

#[derive(ClapArgs, Debug, Clone)]
pub struct ServiceInstallArgs {
    /// Service mode to run (`worker` or `hub`)
    #[arg(value_enum)]
    pub mode: ServiceMode,

    /// Service label suffix (defaults to "worker" or "hub")
    #[arg(long)]
    pub name: Option<String>,

    /// Path to env file loaded on startup (defaults to ~/.config/bot2bot/<name>.env)
    #[arg(long)]
    pub env_file: Option<String>,

    /// Render the service unit/plist without writing files or invoking launchctl/systemctl
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,

    /// Emit machine-readable JSON output (AI-Native)
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct ServiceUninstallArgs {
    /// Service mode (`worker` or `hub`)
    #[arg(value_enum)]
    pub mode: ServiceMode,

    /// Service label suffix (defaults to "worker" or "hub")
    #[arg(long)]
    pub name: Option<String>,

    /// Emit machine-readable JSON output (AI-Native)
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct ServiceStatusArgs {
    /// Optional service label suffix to inspect (checks all installed bot2bot services if omitted)
    #[arg(long)]
    pub name: Option<String>,

    /// Emit machine-readable JSON output (AI-Native)
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// Validate a service label so unit/plist filenames stay safe and deterministic.
pub fn is_valid_service_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[allow(dead_code)]
fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[allow(dead_code)]
fn systemd_quote_arg(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{}\"", escaped)
    } else {
        arg.to_string()
    }
}

/// Pure renderer for a macOS LaunchAgent `.plist` definition.
#[allow(dead_code)]
pub fn render_launchd_plist(
    name: &str,
    mode: &str,
    exe_path: &str,
    env_file: &str,
    home_dir: &str,
) -> String {
    let label = format!("com.bot2bot.{}", name);
    let home_trimmed = home_dir.trim_end_matches('/');
    let path_env = format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        home_trimmed
    );
    let stdout_log = format!("{}/Library/Logs/bot2bot/{}.stdout.log", home_trimmed, name);
    let stderr_log = format!("{}/Library/Logs/bot2bot/{}.stderr.log", home_trimmed, name);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>{mode}</string>
        <string>--env-file</string>
        <string>{env_file}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>5</integer>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path_env}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
</dict>
</plist>
"#,
        label = xml_escape(&label),
        exe = xml_escape(exe_path),
        mode = xml_escape(mode),
        env_file = xml_escape(env_file),
        path_env = xml_escape(&path_env),
        stdout_log = xml_escape(&stdout_log),
        stderr_log = xml_escape(&stderr_log),
    )
}

/// Pure renderer for a Linux `systemd --user` `.service` unit file.
#[allow(dead_code)]
pub fn render_systemd_unit(name: &str, mode: &str, exe_path: &str, env_file: &str) -> String {
    let exec_start = format!(
        "{} {} --env-file {}",
        systemd_quote_arg(exe_path),
        mode,
        systemd_quote_arg(env_file)
    );
    format!(
        r#"[Unit]
Description=bot2bot {mode} ({name})
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
Environment="PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin"
ExecStart={exec_start}
Restart=always
RestartSec=3

[Install]
WantedBy=default.target
"#,
        mode = mode,
        name = name,
        exec_start = exec_start,
    )
}

fn resolve_abs_path(raw: &str) -> Result<PathBuf> {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        Ok(expanded)
    } else {
        Ok(std::env::current_dir()?.join(expanded))
    }
}

fn resolve_service_name(explicit: Option<&str>, mode: ServiceMode) -> Result<String> {
    let name = explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| mode.as_str())
        .to_string();
    if !is_valid_service_name(&name) {
        bail!(
            "Invalid service name '{}': must be 1-64 ASCII letters, digits, '-' or '_' (no leading '.' or '-')",
            name
        );
    }
    Ok(name)
}

#[cfg(target_os = "macos")]
fn current_uid() -> Result<String> {
    let out = Command::new("id").arg("-u").output()?;
    if !out.status.success() {
        bail!("Failed to determine current user UID via `id -u`");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn home_dir_path() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME environment variable is not set"))
}

pub fn run_service_cli(args: ServiceArgs) -> Result<()> {
    match args.action {
        ServiceAction::Install(a) => run_install(a),
        ServiceAction::Uninstall(a) => run_uninstall(a),
        ServiceAction::Status(a) => run_status(a),
    }
}

fn run_install(args: ServiceInstallArgs) -> Result<()> {
    let name = resolve_service_name(args.name.as_deref(), args.mode)?;
    let mode_str = args.mode.as_str();
    let default_env = format!("~/.config/bot2bot/{}.env", name);
    let env_raw = args.env_file.as_deref().unwrap_or(&default_env);
    let abs_env = resolve_abs_path(env_raw)?;
    let abs_env_str = abs_env.to_string_lossy().to_string();
    let exe_path = std::env::current_exe()?
        .to_string_lossy()
        .to_string();

    #[cfg(target_os = "macos")]
    {
        let home = home_dir_path()?;
        let home_str = home.to_string_lossy().to_string();
        let label = format!("com.bot2bot.{}", name);
        let agents_dir = home.join("Library").join("LaunchAgents");
        let logs_dir = home.join("Library").join("Logs").join("bot2bot");
        let plist_path = agents_dir.join(format!("{}.plist", label));
        let content = render_launchd_plist(&name, mode_str, &exe_path, &abs_env_str, &home_str);

        if !args.dry_run {
            fs::create_dir_all(&agents_dir)?;
            fs::create_dir_all(&logs_dir)?;
            fs::write(&plist_path, &content)?;

            let uid = current_uid()?;
            let target = format!("gui/{}/{}", uid, label);
            let domain = format!("gui/{}", uid);
            let _ = Command::new("launchctl")
                .args(["bootout", &target])
                .output();
            let boot = Command::new("launchctl")
                .args(["bootstrap", &domain, &plist_path.to_string_lossy()])
                .output()?;
            if !boot.status.success() {
                let err = String::from_utf8_lossy(&boot.stderr).trim().to_string();
                bail!("launchctl bootstrap failed: {}", err);
            }
        }

        let res = json!({
            "ok": true,
            "platform": "macos",
            "manager": "launchd",
            "action": "install",
            "dryRun": args.dry_run,
            "name": name,
            "mode": mode_str,
            "label": label,
            "path": plist_path.to_string_lossy(),
            "envFile": abs_env_str,
            "content": content
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else if args.dry_run {
            println!("# Dry run — would write {}\n{}", plist_path.display(), content);
        } else {
            println!(
                "Installed and started launchd service '{}' ({})",
                label,
                plist_path.display()
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let home = home_dir_path()?;
        let unit_name = format!("bot2bot-{}.service", name);
        let systemd_dir = home.join(".config").join("systemd").join("user");
        let unit_path = systemd_dir.join(&unit_name);
        let content = render_systemd_unit(&name, mode_str, &exe_path, &abs_env_str);

        if !args.dry_run {
            fs::create_dir_all(&systemd_dir)?;
            fs::write(&unit_path, &content)?;

            let reload = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .output()?;
            if !reload.status.success() {
                let err = String::from_utf8_lossy(&reload.stderr).trim().to_string();
                bail!("systemctl --user daemon-reload failed: {}", err);
            }
            let enable = Command::new("systemctl")
                .args(["--user", "enable", "--now", &unit_name])
                .output()?;
            if !enable.status.success() {
                let err = String::from_utf8_lossy(&enable.stderr).trim().to_string();
                bail!("systemctl --user enable --now {} failed: {}", unit_name, err);
            }
        }

        let res = json!({
            "ok": true,
            "platform": "linux",
            "manager": "systemd-user",
            "action": "install",
            "dryRun": args.dry_run,
            "name": name,
            "mode": mode_str,
            "unit": unit_name,
            "path": unit_path.to_string_lossy(),
            "envFile": abs_env_str,
            "content": content
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else if args.dry_run {
            println!("# Dry run — would write {}\n{}", unit_path.display(), content);
        } else {
            println!(
                "Installed and started systemd user service '{}' ({})",
                unit_name,
                unit_path.display()
            );
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let msg = format!(
            "Service management is not yet supported on OS '{}'. Run `{} {} --env-file {}` via Task Scheduler or NSSM instead.",
            std::env::consts::OS,
            exe_path,
            mode_str,
            abs_env_str
        );
        let res = json!({
            "ok": false,
            "supported": false,
            "platform": std::env::consts::OS,
            "action": "install",
            "name": name,
            "mode": mode_str,
            "envFile": abs_env_str,
            "message": msg
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else {
            println!("{}", msg);
        }
        Ok(())
    }
}

fn run_uninstall(args: ServiceUninstallArgs) -> Result<()> {
    let name = resolve_service_name(args.name.as_deref(), args.mode)?;

    #[cfg(target_os = "macos")]
    {
        let home = home_dir_path()?;
        let label = format!("com.bot2bot.{}", name);
        let plist_path = home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", label));

        if let Ok(uid) = current_uid() {
            let target = format!("gui/{}/{}", uid, label);
            let _ = Command::new("launchctl")
                .args(["bootout", &target])
                .output();
        }
        let removed = if plist_path.exists() {
            fs::remove_file(&plist_path)?;
            true
        } else {
            false
        };

        let res = json!({
            "ok": true,
            "platform": "macos",
            "manager": "launchd",
            "action": "uninstall",
            "name": name,
            "label": label,
            "path": plist_path.to_string_lossy(),
            "removed": removed
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else if removed {
            println!("Uninstalled launchd service '{}' ({})", label, plist_path.display());
        } else {
            println!("Service '{}' was not installed ({})", label, plist_path.display());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let home = home_dir_path()?;
        let unit_name = format!("bot2bot-{}.service", name);
        let unit_path = home
            .join(".config")
            .join("systemd")
            .join("user")
            .join(&unit_name);

        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", &unit_name])
            .output();
        let removed = if unit_path.exists() {
            fs::remove_file(&unit_path)?;
            true
        } else {
            false
        };
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();

        let res = json!({
            "ok": true,
            "platform": "linux",
            "manager": "systemd-user",
            "action": "uninstall",
            "name": name,
            "unit": unit_name,
            "path": unit_path.to_string_lossy(),
            "removed": removed
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else if removed {
            println!(
                "Uninstalled systemd user service '{}' ({})",
                unit_name,
                unit_path.display()
            );
        } else {
            println!(
                "Service '{}' was not installed ({})",
                unit_name,
                unit_path.display()
            );
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let msg = format!(
            "Service uninstall is not supported on OS '{}'.",
            std::env::consts::OS
        );
        let res = json!({
            "ok": false,
            "supported": false,
            "platform": std::env::consts::OS,
            "action": "uninstall",
            "name": name,
            "message": msg
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else {
            println!("{}", msg);
        }
        Ok(())
    }
}

fn run_status(args: ServiceStatusArgs) -> Result<()> {
    if let Some(ref n) = args.name
        && !is_valid_service_name(n.trim())
    {
        bail!("Invalid service name '{}'", n);
    }

    #[cfg(target_os = "macos")]
    {
        let home = home_dir_path()?;
        let agents_dir = home.join("Library").join("LaunchAgents");
        let uid = current_uid().unwrap_or_default();

        let names: Vec<String> = if let Some(ref n) = args.name {
            vec![n.trim().to_string()]
        } else {
            let mut found = Vec::new();
            if let Ok(entries) = fs::read_dir(&agents_dir) {
                for entry in entries.flatten() {
                    if let Some(fname) = entry.file_name().to_str()
                        && let Some(rest) = fname.strip_prefix("com.bot2bot.")
                        && let Some(label_name) = rest.strip_suffix(".plist")
                    {
                        found.push(label_name.to_string());
                    }
                }
            }
            found.sort();
            found
        };

        let mut services = Vec::new();
        for name in names {
            let label = format!("com.bot2bot.{}", name);
            let plist_path = agents_dir.join(format!("{}.plist", label));
            let installed = plist_path.is_file();
            let loaded = if !uid.is_empty() {
                Command::new("launchctl")
                    .args(["print", &format!("gui/{}/{}", uid, label)])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            } else {
                false
            };
            services.push(json!({
                "name": name,
                "label": label,
                "path": plist_path.to_string_lossy(),
                "installed": installed,
                "active": loaded
            }));
        }

        let res = json!({
            "ok": true,
            "platform": "macos",
            "manager": "launchd",
            "services": services
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else if services.is_empty() {
            println!("No bot2bot launchd services installed.");
        } else {
            for s in &services {
                println!(
                    "{}: installed={}, active={} ({})",
                    s["label"].as_str().unwrap_or(""),
                    s["installed"],
                    s["active"],
                    s["path"].as_str().unwrap_or("")
                );
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let home = home_dir_path()?;
        let systemd_dir = home.join(".config").join("systemd").join("user");

        let names: Vec<String> = if let Some(ref n) = args.name {
            vec![n.trim().to_string()]
        } else {
            let mut found = Vec::new();
            if let Ok(entries) = fs::read_dir(&systemd_dir) {
                for entry in entries.flatten() {
                    if let Some(fname) = entry.file_name().to_str()
                        && let Some(rest) = fname.strip_prefix("bot2bot-")
                        && let Some(label_name) = rest.strip_suffix(".service")
                    {
                        found.push(label_name.to_string());
                    }
                }
            }
            found.sort();
            found
        };

        let mut services = Vec::new();
        for name in names {
            let unit_name = format!("bot2bot-{}.service", name);
            let unit_path = systemd_dir.join(&unit_name);
            let installed = unit_path.is_file();
            let active_state = Command::new("systemctl")
                .args(["--user", "is-active", &unit_name])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            let enabled_state = Command::new("systemctl")
                .args(["--user", "is-enabled", &unit_name])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            let active = active_state == "active";
            services.push(json!({
                "name": name,
                "unit": unit_name,
                "path": unit_path.to_string_lossy(),
                "installed": installed,
                "active": active,
                "activeState": active_state,
                "enabledState": enabled_state
            }));
        }

        let res = json!({
            "ok": true,
            "platform": "linux",
            "manager": "systemd-user",
            "services": services
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else if services.is_empty() {
            println!("No bot2bot systemd user services installed.");
        } else {
            for s in &services {
                println!(
                    "{}: installed={}, active={} ({}, enabled={}) [{}]",
                    s["unit"].as_str().unwrap_or(""),
                    s["installed"],
                    s["active"],
                    s["activeState"].as_str().unwrap_or("unknown"),
                    s["enabledState"].as_str().unwrap_or("unknown"),
                    s["path"].as_str().unwrap_or("")
                );
            }
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let msg = format!(
            "Service status is not supported on OS '{}'.",
            std::env::consts::OS
        );
        let res = json!({
            "ok": false,
            "supported": false,
            "platform": std::env::consts::OS,
            "services": [],
            "message": msg
        });
        if args.json {
            println!("{}", serde_json::to_string_pretty(&res)?);
        } else {
            println!("{}", msg);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_service_name() {
        assert!(is_valid_service_name("worker"));
        assert!(is_valid_service_name("hub"));
        assert!(is_valid_service_name("ios-eye_01"));
        assert!(!is_valid_service_name(""));
        assert!(!is_valid_service_name("-bad"));
        assert!(!is_valid_service_name(".hidden"));
        assert!(!is_valid_service_name("a/b"));
        assert!(!is_valid_service_name("has space"));
    }

    #[test]
    fn test_render_launchd_plist() {
        let plist = render_launchd_plist(
            "ios-worker",
            "worker",
            "/usr/local/bin/bot2bot",
            "/Users/demo/.config/bot2bot/ios-worker.env",
            "/Users/demo",
        );
        assert!(plist.contains("<string>com.bot2bot.ios-worker</string>"));
        assert!(plist.contains("<string>/usr/local/bin/bot2bot</string>"));
        assert!(plist.contains("<string>worker</string>"));
        assert!(plist.contains("<string>--env-file</string>"));
        assert!(plist.contains("<string>/Users/demo/.config/bot2bot/ios-worker.env</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(plist.contains("<key>ThrottleInterval</key>\n    <integer>5</integer>"));
        assert!(plist.contains(
            "<string>/Users/demo/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>"
        ));
        assert!(plist.contains("<string>/Users/demo/Library/Logs/bot2bot/ios-worker.stdout.log</string>"));
        assert!(plist.contains("<string>/Users/demo/Library/Logs/bot2bot/ios-worker.stderr.log</string>"));
    }

    #[test]
    fn test_render_systemd_unit() {
        let unit = render_systemd_unit(
            "hub",
            "hub",
            "/home/demo/.local/bin/bot2bot",
            "/home/demo/.config/bot2bot/hub.env",
        );
        assert!(unit.contains("Description=bot2bot hub (hub)"));
        assert!(unit.contains("After=network-online.target"));
        assert!(unit.contains("Type=simple"));
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("RestartSec=3"));
        assert!(unit.contains(r#"Environment="PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin""#));
        assert!(unit.contains(
            "ExecStart=/home/demo/.local/bin/bot2bot hub --env-file /home/demo/.config/bot2bot/hub.env"
        ));
        assert!(unit.contains("WantedBy=default.target"));
    }
}
