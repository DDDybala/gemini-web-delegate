use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use serde_json::{Map, Value, json};

use crate::sandbox::strip_verbatim_prefix;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SetupTargetAgent {
    Antigravity,
    Codex,
    Claude,
    Cursor,
    All,
}

#[derive(Debug, Clone)]
pub struct SetupAgentOptions {
    pub agent: SetupTargetAgent,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: String,
    pub ui_mode: Option<String>,
    pub web_model: String,
    pub thinking: String,
    pub dry_run: bool,
    pub sync_rules: bool,
}

pub fn run_setup_agent(opts: SetupAgentOptions) -> i32 {
    match apply_setup(&opts, &mut io::stdout().lock()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("gemlatch setup-agent: {e}");
            1
        }
    }
}

fn build_mcp_stdio_args(opts: &SetupAgentOptions) -> Vec<String> {
    let mut args: Vec<String> = [
        "mcp-stdio",
        "--port",
        &opts.port.to_string(),
        "--cdp-port",
        &opts.cdp_port.to_string(),
        "--mention",
        &opts.mention,
        "--web-model",
        &opts.web_model,
        "--thinking",
        &opts.thinking,
        "--auto-approve-safe-tools",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if let Some(mode) = opts
        .ui_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--ui-mode".to_owned());
        args.push(mode.to_owned());
    }
    args
}

fn apply_setup(opts: &SetupAgentOptions, out: &mut impl Write) -> io::Result<()> {
    let (exe, home) = (strip_verbatim_prefix(env::current_exe()?), home_dir()?);
    let exe_str = exe.display().to_string();
    let args = build_mcp_stdio_args(opts);
    let all = opts.agent == SetupTargetAgent::All;
    let targets = if all {
        vec![
            SetupTargetAgent::Antigravity,
            SetupTargetAgent::Codex,
            SetupTargetAgent::Claude,
            SetupTargetAgent::Cursor,
        ]
    } else {
        vec![opts.agent]
    };
    for agent in targets {
        match agent {
            SetupTargetAgent::Antigravity => {
                let p = home.join(".gemini/config/mcp_config.json");
                if !all || p.parent().is_some_and(Path::exists) {
                    upsert_json_mcp(&p, &exe_str, &args, opts.dry_run, out)?;
                }
                let legacy = home.join(".gemini/antigravity/mcp_config.json");
                if legacy.parent().is_some_and(Path::exists) {
                    upsert_json_mcp(&legacy, &exe_str, &args, opts.dry_run, out)?;
                }
            }
            SetupTargetAgent::Codex => {
                let p = home.join(".codex/config.toml");
                if !all || p.parent().is_some_and(Path::exists) {
                    upsert_codex_toml(&p, &exe_str, &args, opts.dry_run, out)?;
                }
            }
            SetupTargetAgent::Claude => {
                let p = home.join(".claude.json");
                if !all || p.exists() {
                    upsert_json_mcp(&p, &exe_str, &args, opts.dry_run, out)?;
                }
            }
            SetupTargetAgent::Cursor => {
                let p = home.join(".cursor/mcp.json");
                if !all || p.parent().is_some_and(Path::exists) {
                    upsert_json_mcp(&p, &exe_str, &args, opts.dry_run, out)?;
                }
            }
            SetupTargetAgent::All => {}
        }
    }
    if opts.sync_rules {
        let mut cands = Vec::new();
        if let Some(d) = exe.parent() {
            cands.push(d.join("config/delegation-rule.md"));
            if let Some(p) = d.parent() {
                cands.push(p.join("config/delegation-rule.md"));
            }
        }
        if let Ok(c) = env::current_dir() {
            cands.extend([
                c.join("gemini-long-tx/config/delegation-rule.md"),
                c.join("config/delegation-rule.md"),
            ]);
        }
        if let Some(src) = cands.into_iter().find(|p| p.is_file()) {
            sync_rule_file(
                &src,
                &home.join(".gemini/config/rules/gemlatch-delegation.md"),
                opts.dry_run,
                out,
            )?;
        } else {
            writeln!(
                out,
                "Skipped rule sync: delegation-rule.md not found near executable or cwd"
            )?;
        }
    }
    Ok(())
}

fn sync_rule_file(src: &Path, dst: &Path, dry_run: bool, out: &mut impl Write) -> io::Result<()> {
    let bytes = fs::read(src)?;
    if dry_run {
        return writeln!(
            out,
            "[dry-run] sync rule {} -> {}",
            src.display(),
            dst.display()
        );
    }
    write_with_backup(dst, &bytes)?;
    writeln!(
        out,
        "Synced delegation rule {} -> {}",
        src.display(),
        dst.display()
    )
}

fn upsert_json_mcp(
    path: &Path,
    command: &str,
    args: &[String],
    dry_run: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut root: Value = if path.is_file() {
        let raw = fs::read_to_string(path)?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(raw.trim()).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid JSON in {}: {e}", path.display()),
                )
            })?
        }
    } else {
        json!({})
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| io::Error::other(format!("{} root must be JSON object", path.display())))?;
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| io::Error::other("mcpServers must be JSON object"))?;
    servers.insert(
        "gemlatch".to_owned(),
        json!({ "command": command, "args": args }),
    );
    let rendered = format!(
        "{}\n",
        serde_json::to_string_pretty(&root).map_err(io::Error::other)?
    );
    if dry_run {
        return writeln!(out, "[dry-run] {}: \n{rendered}", path.display());
    }
    write_with_backup(path, rendered.as_bytes())?;
    writeln!(
        out,
        "Configured MCP server 'gemlatch' in {}",
        path.display()
    )
}

fn upsert_codex_toml(
    path: &Path,
    command: &str,
    args: &[String],
    dry_run: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let existing = if path.is_file() {
        fs::read_to_string(path)?
    } else {
        String::new()
    };
    let mut table: toml::Table = if existing.trim().is_empty() {
        toml::Table::new()
    } else {
        toml::from_str(&existing).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid TOML in {}: {e}", path.display()),
            )
        })?
    };
    let servers = table
        .entry("mcp_servers")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| io::Error::other("mcp_servers must be a TOML table"))?;
    let mut entry = toml::Table::new();
    entry.insert("command".into(), toml::Value::String(command.to_owned()));
    entry.insert(
        "args".into(),
        toml::Value::Array(args.iter().cloned().map(toml::Value::String).collect()),
    );
    servers.insert("gemlatch".into(), toml::Value::Table(entry));
    let rendered = toml::to_string_pretty(&table).map_err(io::Error::other)?;
    if dry_run {
        return writeln!(out, "[dry-run] {}: \n{rendered}", path.display());
    }
    write_with_backup(path, rendered.as_bytes())?;
    writeln!(
        out,
        "Configured MCP server 'gemlatch' in {}",
        path.display()
    )
}

fn write_with_backup(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(existing) = fs::read(path) {
        if existing == bytes {
            return Ok(());
        }
        fs::write(format!("{}.bak", path.display()), existing)?;
    }
    fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))?;
    crate::fs_util::write_atomic(path, bytes)
}

fn home_dir() -> io::Result<PathBuf> {
    let vars = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    vars.into_iter()
        .filter_map(env::var_os)
        .find(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("home directory unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn json_and_toml_mcp_upserts_preserve_existing_entries_and_create_bak() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("mcp_config.json");
        fs::write(&json_path, r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        let mut buf = Vec::new();
        upsert_json_mcp(
            &json_path,
            "gemlatch.exe",
            &["mcp-stdio".into()],
            false,
            &mut buf,
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&fs::read_to_string(&json_path).unwrap()).unwrap();
        assert_eq!(parsed["mcpServers"]["other"]["command"], "x");
        assert_eq!(parsed["mcpServers"]["gemlatch"]["command"], "gemlatch.exe");
        assert!(dir.path().join("mcp_config.json.bak").is_file());

        let toml_path = dir.path().join("config.toml");
        fs::write(&toml_path, "model = \"gpt\"\n").unwrap();
        upsert_codex_toml(
            &toml_path,
            "gemlatch.exe",
            &["mcp-stdio".into()],
            false,
            &mut buf,
        )
        .unwrap();
        let raw_toml = fs::read_to_string(&toml_path).unwrap();
        assert!(raw_toml.contains("model = \"gpt\""));
        assert!(raw_toml.contains("[mcp_servers.gemlatch]"));
        assert!(dir.path().join("config.toml.bak").is_file());

        let rule_src = dir.path().join("delegation-rule.md");
        let rule_dst = dir.path().join("rules").join("gemlatch-delegation.md");
        fs::write(&rule_src, "# Rule v1\n").unwrap();
        sync_rule_file(&rule_src, &rule_dst, false, &mut buf).unwrap();
        assert_eq!(fs::read_to_string(&rule_dst).unwrap(), "# Rule v1\n");
        fs::write(&rule_src, "# Rule v2\n").unwrap();
        sync_rule_file(&rule_src, &rule_dst, false, &mut buf).unwrap();
        assert_eq!(fs::read_to_string(&rule_dst).unwrap(), "# Rule v2\n");
        assert!(
            dir.path()
                .join("rules")
                .join("gemlatch-delegation.md.bak")
                .is_file()
        );

        let args = build_mcp_stdio_args(&SetupAgentOptions {
            agent: SetupTargetAgent::Antigravity,
            port: 18020,
            cdp_port: 9222,
            mention: "agy".into(),
            ui_mode: Some("chat".into()),
            web_model: "Neon,Hydrogen".into(),
            thinking: "high".into(),
            dry_run: true,
            sync_rules: false,
        });
        assert!(args.windows(2).any(|w| w == ["--ui-mode", "chat"]));
    }
}
