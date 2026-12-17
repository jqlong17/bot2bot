use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

pub struct BuiltinRunnerMeta {
    pub name: &'static str,
    pub binary: &'static str,
    pub label: &'static str,
}

pub const BUILTIN_RUNNERS: &[BuiltinRunnerMeta] = &[
    BuiltinRunnerMeta {
        name: "agy",
        binary: "agy",
        label: "Antigravity CLI",
    },
    BuiltinRunnerMeta {
        name: "claude",
        binary: "claude",
        label: "Claude Code CLI",
    },
    BuiltinRunnerMeta {
        name: "codex",
        binary: "codex",
        label: "OpenAI Codex CLI",
    },
    BuiltinRunnerMeta {
        name: "gemini",
        binary: "gemini",
        label: "Gemini CLI",
    },
];

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Pure-Rust PATH scanner (cross-platform Linux/macOS/Windows) with zero external crates.
pub fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    find_in_path_var(binary, &path_var)
}

fn find_in_path_var(binary: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    let candidates: Vec<String> = if cfg!(target_os = "windows") {
        vec![
            format!("{}.exe", binary),
            format!("{}.cmd", binary),
            format!("{}.bat", binary),
            binary.to_string(),
        ]
    } else {
        vec![binary.to_string()]
    };

    for dir in env::split_paths(path_var) {
        for cand in &candidates {
            let full = dir.join(cand);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

pub fn discover_available_runners() -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for meta in BUILTIN_RUNNERS {
        if let Some(p) = find_in_path(meta.binary) {
            found.insert(meta.name.to_string(), p.to_string_lossy().to_string());
        }
    }
    found
}

pub fn runner_label(name: &str) -> &'static str {
    BUILTIN_RUNNERS
        .iter()
        .find(|m| m.name == name)
        .map(|m| m.label)
        .unwrap_or("Custom CLI Runner")
}

/// Validate that a runner name is supported and (for `custom`) has a non-empty command template.
pub fn validate_runner(runner_name: &str, custom_cmd_template: Option<&str>) -> Result<()> {
    if runner_name == "custom" {
        let tpl = custom_cmd_template
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("Custom runner selected but --custom-cmd / A2A_CUSTOM_CMD is unset")
            })?;
        if split_simple_args(tpl).is_empty() {
            bail!("Empty custom command template");
        }
        return Ok(());
    }
    if BUILTIN_RUNNERS.iter().any(|m| m.name == runner_name) {
        return Ok(());
    }
    bail!("Unsupported runner: {}", runner_name)
}

/// Build the executable program and argument list for the selected runner.
pub fn build_command(
    runner_name: &str,
    prompt: &str,
    available: &BTreeMap<String, String>,
    custom_cmd_template: Option<&str>,
    extra_args: &[String],
) -> Result<(String, Vec<String>)> {
    validate_runner(runner_name, custom_cmd_template)?;

    if runner_name == "custom" {
        let tpl = custom_cmd_template.expect("validated above");
        let parts = split_simple_args(tpl);
        let program = parts[0].clone();
        let mut args: Vec<String> = parts[1..]
            .iter()
            .map(|p| p.replace("{prompt}", prompt))
            .collect();
        args.extend(extra_args.iter().cloned());
        return Ok((program, args));
    }

    let bin = available
        .get(runner_name)
        .cloned()
        .unwrap_or_else(|| runner_name.to_string());

    let mut args: Vec<String> = match runner_name {
        "agy" => vec![
            "-p".into(),
            prompt.into(),
            "--dangerously-skip-permissions".into(),
            "--output-format".into(),
            "text".into(),
        ],
        "claude" => vec![
            "-p".into(),
            prompt.into(),
            "--dangerously-skip-permissions".into(),
        ],
        "codex" => vec!["exec".into(), prompt.into()],
        "gemini" => vec!["-p".into(), prompt.into()],
        other => bail!("Unsupported runner: {}", other),
    };
    args.extend(extra_args.iter().cloned());
    Ok((bin, args))
}

/// Simple quote-aware tokenizer for CLI templates & extra args.
pub fn split_simple_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;

    for ch in input.chars() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            return Path::new(&home).join(rest);
        }
    } else if path == "~" {
        if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builtin_command_builders() {
        let mut avail = BTreeMap::new();
        avail.insert("agy".into(), "/usr/local/bin/agy".into());
        avail.insert("claude".into(), "/usr/bin/claude".into());
        avail.insert("codex".into(), "/usr/bin/codex".into());
        avail.insert("gemini".into(), "/usr/bin/gemini".into());

        let (bin, args) = build_command("agy", "hello", &avail, None, &[]).unwrap();
        assert_eq!(bin, "/usr/local/bin/agy");
        assert_eq!(args[0], "-p");
        assert_eq!(args[1], "hello");

        let (bin, args) = build_command("codex", "fix bug", &avail, None, &[]).unwrap();
        assert_eq!(bin, "/usr/bin/codex");
        assert_eq!(args, vec!["exec", "fix bug"]);

        let (bin, args) = build_command("gemini", "explain", &avail, None, &[]).unwrap();
        assert_eq!(bin, "/usr/bin/gemini");
        assert_eq!(args, vec!["-p", "explain"]);
    }

    #[test]
    fn test_custom_runner_template() {
        let avail = BTreeMap::new();
        let (bin, args) = build_command(
            "custom",
            "write chapter 1",
            &avail,
            Some("my-cli --run \"{prompt}\""),
            &[],
        )
        .unwrap();
        assert_eq!(bin, "my-cli");
        assert_eq!(args, vec!["--run", "write chapter 1"]);
    }

    #[test]
    fn test_validate_runner() {
        assert!(validate_runner("agy", None).is_ok());
        assert!(validate_runner("claude", None).is_ok());
        assert!(validate_runner("codex", None).is_ok());
        assert!(validate_runner("gemini", None).is_ok());
        assert!(validate_runner("custom", Some("echo {prompt}")).is_ok());
        assert!(validate_runner("custom", None).is_err());
        assert!(validate_runner("custom", Some("   ")).is_err());
        assert!(validate_runner("unknown-cli", None).is_err());
    }

    #[test]
    fn test_split_simple_args_quotes() {
        assert_eq!(
            split_simple_args(r#"my-cli --flag "hello world" 'single arg'"#),
            vec!["my-cli", "--flag", "hello world", "single arg"]
        );
        assert!(split_simple_args("   ").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_find_in_path_requires_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("bot2bot_path_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let non_exec = dir.join("fakecli");
        std::fs::write(&non_exec, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(find_in_path_var("fakecli", dir.as_os_str()).is_none());

        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_in_path_var("fakecli", dir.as_os_str()), Some(non_exec));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
