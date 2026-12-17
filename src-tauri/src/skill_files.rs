//! The Queryfolio skill (`skills/queryfolio`) as files on this machine, for the coding agents
//! of the chat pane.
//!
//! The first message of a chat carries SKILL.md, which points at files under `references/`. The
//! agent opens those only when a question needs them, so they have to be on disk. They are built
//! into the app and written out when an agent starts, so they always match the app version,
//! whether or not the user installed the skill.

use crate::error::AppError;
use crate::query_files::{ensure_dir_700, write_file_atomic};
use std::path::{Path, PathBuf};

macro_rules! skill_files {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../../skills/queryfolio/", $path)))),*]
    };
}

/// Every file of the skill: path inside the skill (with `/`) and content
const FILES: &[(&str, &str)] = skill_files![
    "SKILL.md",
    "references/app-guide.md",
    "references/connections.md",
    "references/files-and-cli.md",
    "references/run-and-log.md",
    "references/secrets-tls-ssh.md",
    "references/settings.md",
    "references/engines/dynamodb.md",
    "references/engines/duckdb.md",
    "references/engines/elasticsearch.md",
    "references/engines/mssql.md",
    "references/engines/redis.md",
    "references/engines/sql.md",
];

/// Writes the skill to `~/.config/queryfolio/skill` and returns that directory
pub fn install() -> Result<PathBuf, AppError> {
    let dir = crate::config::app_config_dir()?.join("skill");
    install_to(&dir)?;
    Ok(dir)
}

/// Files that are up to date are left alone; anything else (another app version, an edit) is
/// replaced. Links are replaced, not followed: a `skill` (or `references`) directory linked to a
/// checkout of the repository would otherwise get its files overwritten.
fn install_to(dir: &Path) -> Result<(), AppError> {
    for sub_dir in ["", "references", "references/engines"] {
        let path = dir.join(sub_dir);
        // Without the trailing separator that join("") adds, which would make it follow the link
        let path: PathBuf = path.components().collect();
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            remove_link(&path)?;
        }
    }
    for (name, content) in FILES {
        let path = dir.join(name);
        // Only a regular file is read (reading a named pipe would block the start of the agent)
        let is_file = std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file());
        if is_file && std::fs::read_to_string(&path).is_ok_and(|current| current == *content) {
            continue;
        }
        if let Some(parent) = path.parent() {
            ensure_dir_700(parent)?;
        }
        write_file_atomic(&path, content)?;
    }
    Ok(())
}

/// Removes a link to a directory, not what it points to
fn remove_link(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    return std::fs::remove_dir(path);
    #[cfg(not(windows))]
    std::fs::remove_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn files_below(dir: &Path, prefix: &str, out: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            if name.starts_with('.') {
                continue;
            }
            if entry.path().is_dir() {
                files_below(&entry.path(), &format!("{prefix}{name}/"), out);
            } else {
                out.insert(format!("{prefix}{name}"));
            }
        }
    }

    #[test]
    fn every_file_of_the_skill_is_built_in() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../skills/queryfolio");
        let mut on_disk = BTreeSet::new();
        files_below(&source, "", &mut on_disk);
        let built_in: BTreeSet<String> = FILES.iter().map(|(name, _)| name.to_string()).collect();
        assert_eq!(built_in, on_disk);
    }

    #[test]
    fn links_between_the_files_resolve() {
        let names: BTreeSet<&str> = FILES.iter().map(|(name, _)| *name).collect();
        for (name, content) in FILES {
            let base = Path::new(name).parent().unwrap();
            for target in md_links(content) {
                let mut parts: Vec<String> = base
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                for part in target.split('/') {
                    if part == ".." {
                        parts.pop();
                    } else {
                        parts.push(part.to_string());
                    }
                }
                let resolved = parts.join("/");
                assert!(names.contains(resolved.as_str()), "{name} links to {target}");
            }
        }
        // Every reference is reachable from SKILL.md
        let from_skill: BTreeSet<String> = md_links(FILES[0].1).into_iter().collect();
        for (name, _) in &FILES[1..] {
            assert!(from_skill.contains(*name), "SKILL.md does not link to {name}");
        }
    }

    /// Targets of the Markdown links to `.md` files inside the skill
    fn md_links(text: &str) -> Vec<String> {
        text.split("](")
            .skip(1)
            .filter_map(|rest| rest.split(')').next())
            .filter(|t| t.ends_with(".md") && !t.contains("://"))
            .map(String::from)
            .collect()
    }

    /// The ```yaml blocks of a file, indentation of the fence removed
    fn yaml_blocks(text: &str) -> Vec<String> {
        let mut blocks = Vec::new();
        let mut lines = text.lines();
        while let Some(line) = lines.next() {
            if line.trim() != "```yaml" {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            let block: Vec<&str> = lines
                .by_ref()
                .take_while(|l| l.trim() != "```")
                .map(|l| l.get(indent..).unwrap_or(""))
                .collect();
            blocks.push(block.join("\n"));
        }
        blocks
    }

    const TOP_LEVEL_KEYS: &[&str] = &[
        "servers",
        "server_templates",
        "config_override_command",
        "config_override_write_command",
        "default_limit",
        "notify_long_query_seconds",
        "sqlfiles_dir",
        "ai",
        "agent",
    ];

    const SERVER_KEYS: &[&str] = &[
        "name", "engine", "description", "host", "port", "schema", "user", "password",
        "password_command", "ssl_mode", "ssl_root_cert", "tls", "ssh_tunnel", "aws_profile",
        "readonly", "allow_dangerous_statements", "color", "folder_name", "template",
    ];

    const TUNNEL_KEYS: &[&str] = &[
        "host", "port", "user", "password", "private_key_path", "private_key_passphrase",
        "identity_agent", "ssh_config",
    ];

    /// The examples are what an agent copies. They go through the parser of the app, and their
    /// keys are compared with the known ones, because the parser drops an unknown key silently
    #[test]
    fn the_yaml_examples_are_valid_configs() {
        let mut engines: BTreeMap<String, usize> = BTreeMap::new();
        for (name, content) in FILES {
            for block in yaml_blocks(content) {
                let doc: serde_yaml::Mapping = serde_yaml::from_str(&block)
                    .unwrap_or_else(|e| panic!("{name}: {e}\n{block}"));
                for key in doc.keys() {
                    let key = key.as_str().unwrap();
                    assert!(TOP_LEVEL_KEYS.contains(&key), "{name}: unknown key {key}");
                }
                if let Some(agent) = doc.get("agent") {
                    let parsed = crate::agent::AgentConfig::from_value(Some(agent)).unwrap();
                    assert!(parsed.is_some(), "{name}: {block}");
                }
                if let Some(ai) = doc.get("ai") {
                    assert!(crate::ai::resolve_ai_config(Some(ai)).unwrap().is_some());
                }
                let list = |key: &str| {
                    doc.get(key)
                        .and_then(|v| v.as_sequence())
                        .cloned()
                        .unwrap_or_default()
                };
                for key in ["servers", "server_templates"] {
                    if let Some(value) = doc.get(key) {
                        let entries = value.as_sequence().map_or(0, Vec::len);
                        assert!(entries > 0, "{name}: {key} must be a list\n{block}");
                    }
                }
                let servers = list("servers");
                let templates = list("server_templates");
                let nested: Vec<serde_yaml::Value> = servers
                    .iter()
                    .filter_map(|s| s.get("servers")?.as_sequence().cloned())
                    .flatten()
                    .collect();
                let plain = servers.iter().filter(|s| s.get("servers").is_none());
                for entry in plain.chain(&nested).chain(&templates) {
                    for key in entry.as_mapping().unwrap().keys() {
                        let key = key.as_str().unwrap();
                        assert!(SERVER_KEYS.contains(&key), "{name}: unknown key {key}");
                    }
                    let tunnel = entry.get("ssh_tunnel").and_then(|t| t.as_mapping());
                    for key in tunnel.iter().flat_map(|t| t.keys()) {
                        let key = key.as_str().unwrap();
                        assert!(TUNNEL_KEYS.contains(&key), "{name}: unknown tunnel key {key}");
                    }
                }
                crate::connections::validate_servers(&servers, &templates)
                    .unwrap_or_else(|e| panic!("{name}: {e}\n{block}"));
                for server in
                    crate::config::parse_server_entries(&servers, &templates, name).unwrap()
                {
                    // `schema` is the file / the region there, and connecting fails without it
                    if ["sqlite", "duckdb", "dynamodb"].contains(&server.engine.as_str()) {
                        assert!(server.schema.is_some(), "{name}: no schema\n{block}");
                    }
                    server.sql_ssl_mode().unwrap();
                    server.sql_ssl_root_cert().unwrap();
                    *engines.entry(server.engine).or_default() += 1;
                }
            }
        }
        for engine in [
            "postgres", "mysql", "sqlite", "duckdb", "mssql", "redis", "elasticsearch", "dynamodb",
        ] {
            assert!(engines.contains_key(engine), "no example for {engine}");
        }
    }

    #[test]
    fn installing_repairs_changed_files_and_replaces_links() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("skill");
        install_to(&dir).unwrap();
        for (name, content) in FILES {
            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), *content);
        }
        let edited = dir.join("references/settings.md");
        std::fs::write(&edited, "old version").unwrap();
        #[cfg(unix)]
        let outside = {
            let outside = tmp.path().join("outside.md");
            std::fs::write(&outside, "keep me").unwrap();
            std::fs::remove_file(dir.join("SKILL.md")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("SKILL.md")).unwrap();
            outside
        };
        install_to(&dir).unwrap();
        for (name, content) in FILES {
            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), *content);
        }
        #[cfg(unix)]
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "keep me");
    }

    #[cfg(unix)]
    #[test]
    fn linked_directories_are_replaced_not_written_into() {
        for linked in ["skill", "skill/references", "skill/references/engines"] {
            let tmp = tempfile::tempdir().unwrap();
            let checkout = tmp.path().join("checkout");
            for sub_dir in ["", "references", "references/engines"] {
                std::fs::create_dir_all(checkout.join(sub_dir)).unwrap();
            }
            for (name, _) in FILES {
                std::fs::write(checkout.join(name), "my edit").unwrap();
                // The same files as seen from a link to a deeper directory
                let file = Path::new(name).file_name().unwrap();
                std::fs::write(checkout.join(file), "my edit").unwrap();
            }
            let dir = tmp.path().join("skill");
            let link = tmp.path().join(linked);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&checkout, &link).unwrap();

            install_to(&dir).unwrap();

            for (name, content) in FILES {
                assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), *content);
                let file = Path::new(name).file_name().unwrap();
                for path in [checkout.join(name), checkout.join(file)] {
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), "my edit", "{linked}");
                }
            }
        }
    }
}
