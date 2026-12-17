use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::error::AppError;

/// Timeout (seconds) for running config_override_command / config_override_write_command /
/// password_command.
/// Required because a command that hangs forever waiting for authentication (1Password etc.) would
/// freeze the caller.
const SOURCE_COMMAND_TIMEOUT_SECS: u64 = 60;

/// Returns the ~/.config/queryfolio directory.
pub fn app_config_dir() -> Result<PathBuf, AppError> {
    let home = dirs::home_dir()
        .ok_or_else(|| AppError::Config("Could not determine the home directory".into()))?;
    Ok(home.join(".config").join("queryfolio"))
}

/// Expands a leading ~ in a path string to the home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// Template for the config.yml created automatically on first launch.
/// It must parse as a valid configuration as-is (zero connections).
const CONFIG_TEMPLATE: &str = r#"# Queryfolio config file
# See config.example.yaml in the repository for the full format.
# https://github.com/cyberneura/queryfolio

# Connection definitions.
#
# servers:
#   - name: local-sqlite
#     description: "Local SQLite file"
#     engine: sqlite
#     schema: ~/data/example.sqlite3
#   - name: dev-postgres
#     engine: postgres
#     host: localhost
#     port: 5432
#     schema: development_db
#     user: dev_user
#     password: your_password

servers: []

# Keep secrets out of this file by fetching them from elsewhere.
#
# config_override_command runs a command whose stdout must be YAML, and merges
# that YAML over this file. The merge is recursive for mappings; scalars and
# lists (including servers) are replaced wholesale. Any key can be
# overridden this way, not just servers.
#
# config_override_command: op read "op://development/queryfolio/config-yaml"
#
# config_override_write_command saves that YAML back from the app: it receives
# the edited YAML on stdin. Example for a 1Password Document item:
#
# config_override_command: op document get queryfolio-config --vault development
# config_override_write_command: op document edit queryfolio-config --vault development -

# Where query files are stored (default: ~/.config/queryfolio/sqlfiles).
# A relative path is resolved against this config directory, not the current
# working directory, so the CLI and a running window always agree on it.
# sqlfiles_dir: ~/queries
#
# Query files live under <sqlfiles_dir>/<folder>/<name>.sql. The per-connection
# folder is <host>_<engine>_<schema>_<user> by default (the connection name is
# not used). Set `folder_name:` on a server to pin the folder explicitly.
"#;

/// Returns the path of the config file that actually exists. Returns None if neither
/// config.yml nor config.yaml exists.
pub fn existing_config_path() -> Result<Option<PathBuf>, AppError> {
    let dir = app_config_dir()?;
    for name in ["config.yml", "config.yaml"] {
        let path = dir.join(name);
        if path.exists() {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Creates the template if neither config.yml nor config.yaml exists.
/// Returns Some(created path) if it was created. Returns None if the file already exists or
/// if the config is overridden via the QUERYFOLIO_CONFIG_YAML environment variable.
pub fn ensure_config_file() -> Result<Option<String>, AppError> {
    let env_override = std::env::var("QUERYFOLIO_CONFIG_YAML")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if env_override {
        return Ok(None);
    }
    ensure_config_file_in(&app_config_dir()?)
}

/// Path of the config file in dir. Prefers config.yml, then config.yaml;
/// if neither exists, returns the config.yml path.
fn config_path_in(dir: &std::path::Path) -> PathBuf {
    let yml = dir.join("config.yml");
    if yml.exists() {
        return yml;
    }
    let yaml = dir.join("config.yaml");
    if yaml.exists() {
        return yaml;
    }
    yml
}

fn ensure_config_file_in(dir: &std::path::Path) -> Result<Option<String>, AppError> {
    let yml = dir.join("config.yml");
    let yaml = dir.join("config.yaml");
    if yml.exists() || yaml.exists() {
        // If the existing file was created with loose permissions (644 depending on umask, etc.),
        // tighten it to owner-only (600). The config may contain connection passwords and SSH key
        // passphrases in plain text. The main path for this fix is AppConfig::load (it runs from
        // build_menu at startup, earlier than the frontend's ensure_config_file), but we also do it
        // here so that the config editor path (read_config_file_in) and files from older versions
        // or created by hand are reliably fixed too.
        #[cfg(unix)]
        {
            tighten_config_permissions(&yml)?;
            tighten_config_permissions(&yaml)?;
        }
        return Ok(None);
    }
    std::fs::create_dir_all(dir)?;
    // Fix the permissions to 600 from the moment of creation. std::fs::write would create the
    // file depending on umask (usually 644), leaving a window right after the write in which
    // other users on the same machine can read the contents. Using create_new (O_EXCL) also
    // prevents the race where another process creates config.yml after the exists check above
    // and we truncate it.
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&yml)
        {
            Ok(mut file) => {
                // mode() is only narrowed further by umask, but to guard against an abnormal umask
                // that
                // drops the owner bits, also set it explicitly on the opened fd.
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                file.write_all(CONFIG_TEMPLATE.as_bytes())?;
                file.sync_all()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Another process created it after the exists check. Do not overwrite; only fix the
                // permissions.
                tighten_config_permissions(&yml)?;
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        }
    }
    #[cfg(not(unix))]
    std::fs::write(&yml, CONFIG_TEMPLATE)?;
    Ok(Some(yml.display().to_string()))
}

/// If the existing config file has group / other permission bits set, narrow it to
/// owner-only (600). Does nothing if it does not exist. On macOS the staff group is shared by
/// all local users, so even 640 leaks to other users. Narrowing to owner-only is the safe choice.
#[cfg(unix)]
fn tighten_config_permissions(path: &std::path::Path) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        // Do nothing if it does not exist (a different extension, or it vanished between the check
        // and stat).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // Propagate other I/O errors instead of swallowing them. Silently returning would make it
        // look like the fix succeeded when it did not.
        Err(e) => return Err(e.into()),
    };
    // Apply only to regular files. If config.yml is a directory (or a symlink to one), setting
    // 600 would drop the owner's search bit (x), making it inaccessible and breaking the
    // subsequent config load. Leave non-files alone.
    if !meta.is_file() {
        return Ok(());
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// SSH tunnel settings. Compatible with sql-agent-mcp-server's config.yaml.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshTunnelConfig {
    /// SSH host. Not required when `ssh_config` is set (the host is then taken
    /// from the ~/.ssh/config alias by the system ssh client).
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// SSH user. Not required when `ssh_config` is set (resolved from
    /// ~/.ssh/config).
    #[serde(default)]
    pub user: String,
    /// queryfolio extension: when set, delegate the tunnel to the system `ssh`
    /// client using this ~/.ssh/config Host alias (`ssh -N -L`). This enables
    /// ProxyJump / multi-hop tunnels and full ssh_config resolution
    /// (HostName / User / Port / ProxyJump). When set, the libssh2 fields
    /// (host / user / password / private_key_* / identity_agent) are ignored;
    /// authentication and host-key checking are handled entirely by OpenSSH.
    #[serde(default)]
    pub ssh_config: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub private_key_path: Option<String>,
    #[serde(default)]
    pub private_key_passphrase: Option<String>,
    /// queryfolio extension: the ssh-agent socket to use for agent
    /// authentication (equivalent to OpenSSH's IdentityAgent). Use "none" to
    /// disable the agent. When omitted, the agent socket is resolved from
    /// ~/.ssh/config (IdentityAgent) and then SSH_AUTH_SOCK. This lets a GUI
    /// launch reach an agent it did not inherit in its environment (e.g. the
    /// 1Password SSH agent).
    #[serde(default)]
    pub identity_agent: Option<String>,
}

fn default_ssh_port() -> u16 {
    22
}

/// Connection target server settings. Compatible with sql-agent-mcp-server's config.yaml.
/// queryfolio extends engine: sqlite and treats schema as the DB file path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// queryfolio extension: explicitly sets the folder name for saved query files.
    /// If omitted, it is built from <host>_<engine>_<schema>_<user>
    /// (name is not used for the folder name). See sqlfiles_folder_name.
    #[serde(default)]
    pub folder_name: Option<String>,
    pub engine: String,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// queryfolio extension: a command whose stdout (minus trailing newlines) is used as the
    /// password. It is not run when the config is loaded or the connection is selected, only
    /// when DbManager::get_pool creates a new pool (and when an expired password is refreshed).
    /// See password_command() for the combinations that are rejected.
    #[serde(default)]
    pub password_command: Option<String>,
    #[serde(default)]
    pub ssh_tunnel: Option<SshTunnelConfig>,
    /// queryfolio extension: if true, use https for connections of HTTP-based engines
    /// (elasticsearch). Defaults to false.
    /// For dynamodb it is used as the scheme when the endpoint is overridden (host specified).
    /// For SQL engines (mysql / postgres / mssql) it is treated as a request to "require TLS and
    /// also verify the certificate" (the default when ssl_mode is omitted becomes verify-full).
    /// For redis it enables a TLS connection (equivalent to `rediss://`). The certificate is
    /// always verified (connection_addr in engines/redis.rs).
    #[serde(default)]
    pub tls: bool,
    /// queryfolio extension: TLS mode for SQL engines (mysql / postgres / mssql).
    /// disable / prefer / require / verify-ca / verify-full.
    /// mssql treats verify-ca the same as verify-full (SQL Server TLS has no setting that
    /// "verifies only the chain and not the host name"; see engines/mssql.rs).
    /// If omitted: verify-full when tls: true, otherwise prefer
    /// (sqlx's default: tries TLS, falls back to plaintext if it cannot be established, and does
    /// not verify the certificate).
    /// For connections through an SSH tunnel the target is 127.0.0.1, so verify-full fails the
    /// certificate host name check (the tunnel itself is encrypted, so stop at require or omit it).
    #[serde(default)]
    pub ssl_mode: Option<String>,
    /// queryfolio extension: path of the root CA certificate (PEM) used to verify the certificate.
    /// ~ is expanded. Specify it when using a self-signed CA with verify-ca / verify-full.
    #[serde(default)]
    pub ssl_root_cert: Option<String>,
    /// queryfolio extension (for dynamodb): AWS profile name passed to aws-config
    /// (~/.aws/config / credentials). If omitted, the default credentials chain
    /// (environment variables -> AWS_PROFILE or the default profile -> web identity ->
    /// ECS -> IMDS). Ignored by other engines.
    #[serde(default)]
    pub aws_profile: Option<String>,
    /// queryfolio extension: if true, refuse to run statements that return no rows (INSERT /
    /// UPDATE / DELETE / DDL, etc.). Defaults to false.
    /// An accident-prevention guard that cannot stop SELECTs calling functions with side effects
    /// (nextval, etc.).
    #[serde(default)]
    pub readonly: bool,
    /// queryfolio extension: if true, allow running dangerous statements (UPDATE / DELETE
    /// without WHERE, DROP / TRUNCATE, etc.). Defaults to false, in which case these statements
    /// are rejected to prevent whole-table destruction or table loss from mistakes.
    /// Even when true, the frontend asks for confirmation before running.
    #[serde(default)]
    pub allow_dangerous_statements: bool,
    /// queryfolio extension: display group name in the connection list.
    /// parse_server_entries sets it on the servers belonging to a servers group entry
    /// (group_name + servers).
    /// A group_name: directly under a server entry is not accepted (it is ignored) because it
    /// would bypass the group entry validation (empty check / unknown key rejection).
    #[serde(default, skip_deserializing)]
    pub group_name: Option<String>,
    /// queryfolio extension: a color that marks the connection in the UI (left edge of the
    /// connections row, toolbar background, dots on the editor / result tabs), so that a
    /// production connection is told apart at a glance (CYBERNEURA-DEV-1207). A CSS named color
    /// or `#rrggbb` / `#rgb`; parse_server_entries validates it with color::normalize_color and
    /// drops anything else with a warning (the value goes into CSS). A server's own color wins
    /// over the color of its group; an invalid own color leaves the server uncolored (it does
    /// not fall back to the group). Read leniently (`color_value_to_raw`): a non-string value
    /// (list / mapping / number) becomes an invalid color that is warned about and dropped,
    /// instead of a deserialization error that would take every connection away.
    #[serde(default, deserialize_with = "deserialize_lenient_color")]
    pub color: Option<String>,
}

/// The raw text of a `color` value for validation. Strings as is; numbers and booleans as
/// their text (they will fail validation with a readable warning); lists and mappings as a
/// placeholder that also fails validation; null / missing as None.
fn color_value_to_raw(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::Null => None,
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::Sequence(_) => Some("<list>".to_string()),
        serde_yaml::Value::Mapping(_) => Some("<mapping>".to_string()),
        serde_yaml::Value::Tagged(t) => color_value_to_raw(&t.value),
    }
}

fn deserialize_lenient_color<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_yaml::Value::deserialize(deserializer)?;
    Ok(color_value_to_raw(&value))
}

/// A stable short hash of a string (the first 8 hex digits of FNV-1a 64-bit).
/// Used to turn identifiers like an AWS access key ID, which we do not want to show as-is but
/// need to tell connections apart, into a folder name (irreversible, no extra crate needed).
fn stable_hash_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (hash >> 32) as u32)
}

/// Sanitizes a string so that it is safe as a folder name on the filesystem.
/// Replaces path separators (/ \) and NUL with _, and avoids a leading dot (hidden / relative).
/// Pre-empts the characters that query_files::validate_component rejects.
fn sanitize_folder_component(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            _ => c,
        })
        .collect();
    s = s.trim().to_string();
    if s.is_empty() {
        return "_".to_string();
    }
    if s.starts_with('.') {
        s.insert(0, '_');
    }
    s
}

/// TLS mode for SQL engines (mysql / postgres).
/// Names and meanings follow the ssl-mode of libpq / MySQL clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlSslMode {
    /// Do not use TLS
    Disable,
    /// Try TLS and fall back to plaintext if it cannot be established. The certificate is not
    /// verified
    /// (sqlx's default)
    Prefer,
    /// Require TLS. The certificate is not verified
    /// (eavesdropping on the path is prevented, but a man-in-the-middle is not).
    /// libpq behaves like verify-ca if ssl_root_cert is given, but **sqlx (0.8 and 0.9) always handles
    /// Require with accept_invalid_certs** (connection/tls.rs in sqlx-postgres), so the certificate
    /// is not verified even if a root CA is passed.
    /// To get verification you must explicitly choose verify-ca / verify-full
    Require,
    /// Require TLS and verify that the server certificate comes from a trusted CA
    VerifyCa,
    /// In addition to VerifyCa, verify that the target host name matches the certificate
    VerifyFull,
}

impl SqlSslMode {
    /// Whether this is a mode that can fall back to plaintext (to warn in the UI / logs)
    pub fn allows_plaintext(self) -> bool {
        matches!(self, SqlSslMode::Disable | SqlSslMode::Prefer)
    }

    /// String representation written in the config (also the value passed to the frontend via
    /// ConnectionInfo)
    pub fn as_str(self) -> &'static str {
        match self {
            SqlSslMode::Disable => "disable",
            SqlSslMode::Prefer => "prefer",
            SqlSslMode::Require => "require",
            SqlSslMode::VerifyCa => "verify-ca",
            SqlSslMode::VerifyFull => "verify-full",
        }
    }
}

impl ServerConfig {
    /// Returns the effective TLS mode for SQL engines.
    ///
    /// Precedence: ssl_mode (explicit) -> verify-full if tls: true -> prefer.
    /// The default stays prefer for backward compatibility (suddenly switching to verify-full
    /// would break connections that worked with, e.g., an internal self-signed certificate).
    /// prefer "falls back to plaintext if TLS cannot be established, and does not verify the
    /// certificate even if it can", so for direct connections specifying tls: true or ssl_mode is
    /// recommended.
    pub fn sql_ssl_mode(&self) -> Result<SqlSslMode, AppError> {
        let Some(raw) = self.ssl_mode.as_deref() else {
            return Ok(if self.tls {
                SqlSslMode::VerifyFull
            } else {
                SqlSslMode::Prefer
            });
        };

        // Treating an empty string as "unset" would silently ignore a setting the user thought they
        // had written
        let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "disable" => Ok(SqlSslMode::Disable),
            "prefer" => Ok(SqlSslMode::Prefer),
            "require" => Ok(SqlSslMode::Require),
            "verify-ca" => Ok(SqlSslMode::VerifyCa),
            "verify-full" => Ok(SqlSslMode::VerifyFull),
            other => Err(AppError::Config(format!(
                "Server '{}': unsupported ssl_mode '{}'. \
                 Use one of: disable / prefer / require / verify-ca / verify-full",
                self.name, other
            ))),
        }
    }

    /// Returns the ssl_root_cert setting value (None if unset).
    ///
    /// Returns an error if it is specified together with a mode that does not verify
    /// (disable / prefer / require). sqlx **silently ignores** the root CA in non-verifying modes,
    /// so leaving the misconception that "I specified a CA, so it must be verified" would make
    /// the user believe the connection is safe while accepting a man-in-the-middle.
    pub fn sql_ssl_root_cert(&self) -> Result<Option<&str>, AppError> {
        let Some(raw) = self.ssl_root_cert.as_deref().map(str::trim) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Err(AppError::Config(format!(
                "Server '{}': ssl_root_cert is empty",
                self.name
            )));
        }

        let mode = self.sql_ssl_mode()?;
        if !matches!(mode, SqlSslMode::VerifyCa | SqlSslMode::VerifyFull) {
            return Err(AppError::Config(format!(
                "Server '{}': ssl_root_cert is ignored with ssl_mode: {} \
                 (the certificate is not verified). Use ssl_mode: verify-ca or \
                 verify-full to verify it, or remove ssl_root_cert.",
                self.name,
                mode.as_str()
            )));
        }
        Ok(Some(raw))
    }

    /// Returns the password_command setting value (None if unset).
    ///
    /// Checked at connect time like ssl_root_cert (rejecting it while loading the config would
    /// take the whole connection list down for one bad entry). Errors when:
    /// - password is also set. Silently preferring one would hide that the other has no effect
    ///   (a password inherited from a template can be dropped with `password: null`)
    /// - the engine does not use a password (sqlite / duckdb)
    /// - it is empty (a key that was written should not quietly mean "unset")
    pub fn password_command(&self) -> Result<Option<&str>, AppError> {
        let Some(raw) = self.password_command.as_deref() else {
            return Ok(None);
        };
        let command = raw.trim();
        if command.is_empty() {
            return Err(AppError::Config(format!(
                "Server '{}': password_command is empty",
                self.name
            )));
        }
        if self.password.is_some() {
            return Err(AppError::Config(format!(
                "Server '{}': set either password or password_command, not both \
                 (to drop a password inherited from a template, write `password: null`)",
                self.name
            )));
        }
        if let Ok(crate::db::Engine::Sqlite | crate::db::Engine::DuckDb) =
            crate::db::parse_engine(&self.engine)
        {
            return Err(AppError::Config(format!(
                "Server '{}': password_command cannot be used with {} \
                 (the engine does not use a password)",
                self.name, self.engine
            )));
        }
        Ok(Some(command))
    }

    /// Returns the folder name for saved query files.
    /// Uses folder_name if set; otherwise builds <host>_<engine>_<schema>_<user> (name is not
    /// used).
    /// Separators and the like are sanitized so the result is safe as a path component.
    pub fn sqlfiles_folder_name(&self) -> String {
        if let Some(folder) = self.folder_name.as_deref() {
            let folder = folder.trim();
            if !folder.is_empty() {
                return sanitize_folder_component(folder);
            }
        }
        // The dynamodb user is an AWS access key ID (a credential identifier), so do not put it in
        // the folder name as-is. Instead tell connections apart with a non-sensitive identifier
        // (the aws_profile name, or a short hash for static keys) — this prevents two connections
        // in
        // the same region that differ only in profile/key from landing in the same folder and
        // mixing
        // their query files
        let dynamodb_discriminator;
        let user = if self.engine.eq_ignore_ascii_case("dynamodb") {
            // Choose the identifier in the same priority order as the authentication resolution
            // (user/password -> aws_profile -> default chain). Reversing it would make two
            // connections
            // ("static key is effective, profile is ignored") land in the same profile-name folder
            // and mix
            if let Some(user) =
                self.user.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                dynamodb_discriminator = format!("key-{}", stable_hash_hex(user));
                &dynamodb_discriminator
            } else if let Some(profile) =
                self.aws_profile.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                profile
            } else {
                ""
            }
        } else {
            self.user.as_deref().unwrap_or("")
        };
        let joined = [
            self.host.as_deref().unwrap_or(""),
            self.engine.as_str(),
            self.schema.as_deref().unwrap_or(""),
            user,
        ]
        .join("_");
        sanitize_folder_component(&joined)
    }
}

/// SSH tunnel info passed to the frontend. Does not include secrets such as passwords or keys.
#[derive(Debug, Clone, Serialize)]
pub struct SshTunnelInfo {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// queryfolio extension: the ~/.ssh/config Host alias when the tunnel is
    /// delegated to the system ssh client. null in the libssh2 mode (host /
    /// port / user are used instead).
    pub ssh_config: Option<String>,
}

impl From<&SshTunnelConfig> for SshTunnelInfo {
    fn from(tunnel: &SshTunnelConfig) -> Self {
        Self {
            host: tunnel.host.clone(),
            port: tunnel.port,
            user: tunnel.user.clone(),
            ssh_config: tunnel
                .ssh_config
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }
}

/// Connection target info passed to the frontend. Does not include secrets such as passwords.
#[derive(Debug, Clone, Serialize)]
pub struct ConnectionInfo {
    pub name: String,
    pub description: Option<String>,
    pub engine: String,
    pub has_ssh_tunnel: bool,
    /// Target host (null if unset)
    pub host: Option<String>,
    /// Target port (null if unset)
    pub port: Option<u16>,
    /// Connection user (null if unset)
    pub user: Option<String>,
    /// Default database (schema) in the config
    pub schema: Option<String>,
    /// SSH tunnel info (secrets excluded). null if no tunnel is used
    pub ssh_tunnel: Option<SshTunnelInfo>,
    /// Read-only connection (refuses to run write statements)
    pub readonly: bool,
    /// Allow running dangerous statements (UPDATE/DELETE without WHERE, DROP/TRUNCATE, etc.).
    /// The frontend asks for confirmation before running even on a connection where this is true
    pub allow_dangerous_statements: bool,
    /// Display group name in the connection list (null if not in a group)
    pub group_name: Option<String>,
    /// Validated color of the connection (its own, else the group's; null if neither). Already
    /// normalized by color::normalize_color, so the frontend can put it into CSS as is
    pub color: Option<String>,
    /// Whether the password is fetched with password_command. Neither the command nor its
    /// output is passed on, only this fact
    pub password_from_command: bool,
    /// Effective TLS mode (string representation of SqlSslMode).
    /// For mysql / postgres / mssql it is the value resolved from ssl_mode / tls; for redis it is
    /// verify-full when tls: true (certificate and host name are both verified) and disable when
    /// false.
    /// null for other engines and when the ssl_mode value is invalid.
    /// The frontend uses it to flag "direct connections that may not be encrypted".
    /// (The sql_ prefix of the field name is a leftover from when it was SQL-only)
    pub sql_ssl_mode: Option<String>,
    /// Declaration of the engine's capabilities (editor language, file extension, UI toggles).
    /// The frontend toggles the UI based on this rather than on the engine name.
    pub capabilities: crate::engines::EngineCapabilities,
}

impl From<&ServerConfig> for ConnectionInfo {
    fn from(server: &ServerConfig) -> Self {
        Self {
            name: server.name.clone(),
            description: server.description.clone(),
            engine: server.engine.clone(),
            has_ssh_tunnel: server.ssh_tunnel.is_some(),
            host: server.host.clone(),
            port: server.port,
            user: server.user.clone(),
            schema: server.schema.clone(),
            ssh_tunnel: server.ssh_tunnel.as_ref().map(SshTunnelInfo::from),
            readonly: server.readonly,
            allow_dangerous_statements: server.allow_dangerous_statements,
            group_name: server.group_name.clone(),
            color: server.color.clone(),
            password_from_command: server.password_command.is_some(),
            // Go through parse_engine so engine name aliases (mariadb / postgresql) are also picked
            // up.
            // A config with an invalid engine name or ssl_mode value errors at connect time, so
            // here we give up on displaying it and use null
            sql_ssl_mode: match crate::db::parse_engine(&server.engine) {
                Ok(crate::db::Engine::MySql)
                | Ok(crate::db::Engine::Postgres)
                | Ok(crate::db::Engine::MsSql) => server
                    .sql_ssl_mode()
                    .ok()
                    .map(|mode| mode.as_str().to_string()),
                // For redis, whether tls is set directly decides TLS vs plaintext (there is no
                // intermediate mode). We still report plaintext as disable because it is the only
                // way to
                // notice that a connection where the user thought they had enabled TLS is actually
                // connecting in plaintext
                // (CYBERNEURA-DEV-420)
                Ok(crate::db::Engine::Redis) => Some(
                    if server.tls {
                        SqlSslMode::VerifyFull
                    } else {
                        SqlSslMode::Disable
                    }
                    .as_str()
                    .to_string(),
                ),
                _ => None,
            },
            capabilities: crate::engines::capabilities_for_name(&server.engine),
        }
    }
}

/// Top-level key for overriding the config with the YAML from an external command.
/// The value is a command string; its stdout (YAML) is recursively merged into the whole config.
pub const CONFIG_OVERRIDE_COMMAND_KEY: &str = "config_override_command";

/// Top-level key for the command that stores the override YAML again (it receives the YAML on
/// stdin). **Only the local config's value is used**: if the fetched YAML could set it, that YAML
/// would decide where the secrets are sent on the next save.
pub const CONFIG_OVERRIDE_WRITE_COMMAND_KEY: &str = "config_override_write_command";

/// Info for display in the frontend. The result of config resolution (contains no secrets).
#[derive(Debug, Serialize)]
pub struct ConfigInfo {
    pub config_path: String,
    pub config_exists: bool,
    pub source: String,
    pub sqlfiles_dir: String,
}

/// Parse result of ~/.config/queryfolio/config.yml (or config.yaml if absent).
///
/// Top-level keys:
/// - servers: list of server definitions
/// - server_templates: templates for connection info
/// - sqlfiles_dir: directory for saved query files (optional)
/// - config_override_command: command that fetches a YAML to override the config (optional)
/// - config_override_write_command: command that stores that YAML again (optional)
///
/// `load` reads only the local file (synchronous). `load_merged` additionally runs
/// config_override_command and returns the config with the fetched YAML recursively merged.
/// Command execution can take several seconds with 1Password etc. and may even ask for
/// Touch ID, so the caller (AppState) must cache it for the session.
pub struct AppConfig {
    doc: serde_yaml::Mapping,
    /// Path of the file that was read. None if it came from the QUERYFOLIO_CONFIG_YAML environment
    /// variable
    source_path: Option<PathBuf>,
    /// The config_override_command actually applied in load_merged.
    /// The key is dropped from the merged doc, so it is saved here for display.
    applied_override: Option<String>,
    /// Dotted paths of the values the override YAML provided (settings::override_key_paths).
    /// The Settings window shows these fields read-only and never writes them locally.
    override_keys: Vec<String>,
}

impl AppConfig {
    /// Loads the config.
    /// If the QUERYFOLIO_CONFIG_YAML environment variable is set, it is treated as the config
    /// file contents (override for development / tests). Otherwise reads config.yml / config.yaml.
    pub fn load() -> Result<Self, AppError> {
        if let Ok(yaml) = std::env::var("QUERYFOLIO_CONFIG_YAML") {
            if !yaml.trim().is_empty() {
                let doc = parse_mapping(&yaml, "env QUERYFOLIO_CONFIG_YAML")?;
                return Ok(Self {
                    doc,
                    source_path: None,
                    applied_override: None,
                    override_keys: Vec::new(),
                });
            }
        }

        let path = Self::find_config_path()?;
        if !path.exists() {
            return Err(AppError::Config(format!(
                "Config file not found. Create {} (see config.example.yaml)",
                path.display()
            )));
        }
        // Before reading, tighten a config file that was left with loose permissions to owner-only.
        // The load from build_menu runs earlier than the frontend's ensure_config_file, so this is
        // the main path for the fix (the config may contain plaintext connection passwords and SSH
        // key passphrases).
        #[cfg(unix)]
        tighten_config_permissions(&path)?;
        let text = std::fs::read_to_string(&path)?;
        let doc = parse_mapping(&text, &path.display().to_string())?;
        Ok(Self {
            doc,
            source_path: Some(path),
            applied_override: None,
            override_keys: Vec::new(),
        })
    }

    /// Reads the local config and, if `config_override_command` is present, runs it and returns
    /// the config with the fetched YAML recursively merged.
    ///
    /// The fetched YAML takes precedence in the merge. Mappings are mixed recursively, while
    /// scalars and sequences (including servers) are replaced wholesale
    /// (element-wise merging of lists is not done because there is no way to decide which items are
    /// "the same").
    pub async fn load_merged() -> Result<Self, AppError> {
        let mut config = Self::load()?;
        let Some(command) = config.override_command()? else {
            return Ok(config);
        };
        let yaml = run_source_command(&command).await?;
        let overrides = parse_mapping(&yaml, &format!("{CONFIG_OVERRIDE_COMMAND_KEY}: {command}"))?;
        config.apply_override(&overrides, command);
        Ok(config)
    }

    /// Merges the fetched YAML into the local config.
    fn apply_override(&mut self, overrides: &serde_yaml::Mapping, command: String) {
        merge_mapping(&mut self.doc, overrides);
        self.override_keys = applied_override_keys(overrides);
        // Do not fetch recursively even if the fetched YAML has config_override_command.
        // Drop the key itself to indicate it has already been applied (the info display uses the
        // local value, so removing it here does not affect the display). The write command is
        // read from the local config only, so neither side's value may survive here
        self.doc.remove(CONFIG_OVERRIDE_COMMAND_KEY);
        self.doc.remove(CONFIG_OVERRIDE_WRITE_COMMAND_KEY);
        self.applied_override = Some(command);
    }

    /// Prefers config.yml, then config.yaml; if neither exists,
    /// returns the default config.yml path.
    fn find_config_path() -> Result<PathBuf, AppError> {
        Ok(config_path_in(&app_config_dir()?))
    }

    /// Row limit automatically applied to a SELECT without LIMIT.
    /// 500 if omitted. Specifying 0 disables it.
    pub fn default_limit(&self) -> u64 {
        self.doc
            .get("default_limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(crate::settings::DEFAULT_LIMIT)
    }

    /// Seconds a query has to run before its end is notified while the window is in the
    /// background (`notify_long_query_seconds`, CYBERNEURA-DEV-1480). 20 if omitted, 0 turns
    /// the notification off. A value that is not a non-negative integer counts as omitted.
    pub fn notify_long_query_seconds(&self) -> u64 {
        self.doc
            .get("notify_long_query_seconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(crate::notify::DEFAULT_NOTIFY_SECONDS)
    }

    /// Resolves the directory for saved query files.
    ///
    /// If a relative path is written, it is **resolved against the config directory
    /// (`~/.config/queryfolio`), not the current directory**. The CLI `write` is written out by the
    /// launched process itself, while the file is opened by the running instance (a different
    /// process with a different cwd), so with cwd as the base the two processes would point to
    /// different places (the written file could not be opened and would be left in an unintended
    /// directory). The cwd (`/`) when the GUI is launched from Finder is also meaningless as a
    /// base, so we anchor to something independent of the process.
    pub fn resolve_sqlfiles_dir(&self) -> Result<PathBuf, AppError> {
        match self.doc.get("sqlfiles_dir").and_then(|v| v.as_str()) {
            Some(dir) if !dir.trim().is_empty() => {
                let path = expand_tilde(dir);
                if path.is_absolute() {
                    Ok(path)
                } else {
                    Ok(app_config_dir()?.join(path))
                }
            }
            _ => Ok(app_config_dir()?.join("sqlfiles")),
        }
    }

    /// Command that fetches the YAML overriding the config (None if unset).
    ///
    /// If the key exists but is not a string or is an empty string, it is an error.
    /// Silently treating it as "unset" would let the app run on the local config without the
    /// override side's connection info or readonly applied, so the problem would go unnoticed.
    pub fn override_command(&self) -> Result<Option<String>, AppError> {
        self.command_setting(CONFIG_OVERRIDE_COMMAND_KEY)
    }

    /// Command that stores the override YAML again (None if unset). Invalid values are errors,
    /// as for `override_command`. Meaningful only on the local config (`load`).
    fn override_write_command(&self) -> Result<Option<String>, AppError> {
        self.command_setting(CONFIG_OVERRIDE_WRITE_COMMAND_KEY)
    }

    fn command_setting(&self, key: &str) -> Result<Option<String>, AppError> {
        let Some(value) = self.doc.get(key) else {
            return Ok(None);
        };
        let command = value
            .as_str()
            .map(str::trim)
            .ok_or_else(|| AppError::Config(format!("{key} must be a string")))?;
        if command.is_empty() {
            return Err(AppError::Config(format!("{key} is empty")));
        }
        Ok(Some(command.to_string()))
    }

    /// The top-level `ai:` section (raw value, unvalidated).
    /// If load_merged has been applied, the ai from the fetched YAML is reflected.
    pub fn ai(&self) -> Option<serde_yaml::Value> {
        self.doc.get("ai").cloned()
    }

    /// The `agent:` section (coding agent for the chat pane and the inline AI field).
    /// Parsed by agent::AgentConfig::from_value
    pub fn agent(&self) -> Option<serde_yaml::Value> {
        self.doc.get("agent").cloned()
    }

    /// Resolves the list of connection servers.
    /// Does no fetching (applying config_override_command is already done in load_merged).
    pub fn resolve_servers(&self) -> Result<Vec<ServerConfig>, AppError> {
        let servers = self
            .doc
            .get("servers")
            .ok_or_else(|| AppError::Config("The config has no servers key".into()))?
            .as_sequence()
            .cloned()
            .ok_or_else(|| {
                // Migration guidance from the old format (sql_servers: {command|env|file: ...}).
                // Just saying "it should be a list" does not tell the user how to fix it
                // (a config still using the old key names gets the same guidance from
                // reject_renamed_keys)
                AppError::Config(format!(
                    "servers must be a list of server definitions. \
                     Source declarations (command / env / file) were \
                     removed; use the top-level {CONFIG_OVERRIDE_COMMAND_KEY} instead \
                     (note: it runs without a shell, so use an absolute path, e.g. \
                     `{CONFIG_OVERRIDE_COMMAND_KEY}: /bin/cat /Users/you/secrets/servers.yaml`)"
                ))
            })?;
        let templates = self
            .doc
            .get("server_templates")
            .and_then(|v| v.as_sequence())
            .cloned()
            .unwrap_or_default();
        parse_server_entries(&servers, &templates, "config")
    }

    /// Returns a summary for info display (contains no secrets).
    pub fn info(&self) -> Result<ConfigInfo, AppError> {
        let config_path = match &self.source_path {
            Some(path) => path.display().to_string(),
            None => "(env QUERYFOLIO_CONFIG_YAML)".to_string(),
        };
        // After merging the key is dropped from the doc, so look at applied_override first.
        // Also fall back to the doc side so that a pre-merge (load) config can be displayed.
        let source = match self
            .applied_override
            .clone()
            .or_else(|| self.override_command().ok().flatten())
        {
            Some(command) => format!("{CONFIG_OVERRIDE_COMMAND_KEY}: {command}"),
            None => "inline".to_string(),
        };
        Ok(ConfigInfo {
            config_path,
            config_exists: true,
            source,
            sqlfiles_dir: self.resolve_sqlfiles_dir()?.display().to_string(),
        })
    }
}

/// Summary for info display when config resolution fails (file missing / YAML broken /
/// the fetch command failed). The error message is put in source so that the frontend can
/// always show something.
pub fn config_info_error(error: &AppError) -> ConfigInfo {
    // Failure can mean not only "the file is missing" but also "it exists but the YAML is
    // broken", so existence is determined independently of whether parsing succeeded
    let (config_path, config_exists) = match AppConfig::find_config_path() {
        Ok(path) => (path.display().to_string(), path.exists()),
        Err(_) => (String::new(), false),
    };
    ConfigInfo {
        config_path,
        config_exists,
        source: format!("(error: {error})"),
        sqlfiles_dir: String::new(),
    }
}

/// Whether the config is overridden by the QUERYFOLIO_CONFIG_YAML environment variable.
/// While overridden there is no file to edit, so it cannot be edited from the editor.
fn config_env_override() -> bool {
    std::env::var("QUERYFOLIO_CONFIG_YAML")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// Reads the contents of config.yml for the config editor.
/// If the file does not exist yet, creates the template first and then reads it.
pub fn read_config_file() -> Result<String, AppError> {
    if config_env_override() {
        return Err(AppError::Config(
            "The config is overridden by QUERYFOLIO_CONFIG_YAML, so there is no file to edit"
                .into(),
        ));
    }
    read_config_file_in(&app_config_dir()?)
}

fn read_config_file_in(dir: &std::path::Path) -> Result<String, AppError> {
    ensure_config_file_in(dir)?;
    Ok(std::fs::read_to_string(config_path_in(dir))?)
}

/// Save from the config editor. Verifies the content is valid YAML before writing.
///
/// The write is done via a temp file + rename so that a failure midway does not leave the
/// existing config half-written and broken.
pub fn write_config_file(content: &str) -> Result<String, AppError> {
    if config_env_override() {
        return Err(AppError::Config(
            "The config is overridden by QUERYFOLIO_CONFIG_YAML, so it cannot be saved".into(),
        ));
    }
    write_config_file_in(&app_config_dir()?, content)
}

fn write_config_file_in(dir: &std::path::Path, content: &str) -> Result<String, AppError> {
    let _guard = crate::settings::lock_config_writes();
    write_config_file_unlocked(dir, content)
}

/// `write_config_file_in` for callers that already hold `settings::CONFIG_WRITE_LOCK`
/// (a read-modify-write such as `add_file_connection_in`).
fn write_config_file_unlocked(dir: &std::path::Path, content: &str) -> Result<String, AppError> {
    // Saving broken YAML as-is would lose the connection list on the next launch, so
    // verify before saving that it parses as a mapping
    parse_mapping(content, "the edited config")?;

    std::fs::create_dir_all(dir)?;
    let path = config_path_in(dir);

    // The config may contain connection passwords and SSH key passphrases in plain text, so
    // it is always written owner-only (600), even if the existing file is 644/640 (inheriting
    // them could leak to other users via the shared staff group on macOS). The write goes
    // through a temp file + rename so a failure midway never leaves a half-written config, and
    // a symlinked config.yml (dotfiles) stays a symlink: the target is replaced, not the link
    // (settings::write_atomically)
    crate::settings::write_atomically(&path, content)?;
    Ok(path.display().to_string())
}

/// Determines the engine (sqlite / duckdb) that connects just by choosing a file, from the
/// extension. Returns None for unsupported extensions.
fn file_connection_engine(path: &std::path::Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "sqlite" | "sqlite3" | "db" => Some("sqlite"),
        "duckdb" => Some("duckdb"),
        _ => None,
    }
}

/// Result of `add_file_connection`.
#[derive(Debug, Serialize, PartialEq)]
pub struct FileConnection {
    /// Name of the connection that was added (or was already registered)
    pub name: String,
    /// Whether it was appended to config.yml. false (nothing written) if a connection for the same
    /// file already exists
    pub added: bool,
}

/// From "Open SQLite / DuckDB file…" on the zero-connection screen, appends one connection
/// for the chosen DB file to the servers in config.yml.
///
/// Re-parsing and re-writing the YAML would lose comments and key order, so it is appended as
/// text (`append_server_entry`). The write goes through the same `write_config_file_in` as the
/// config editor (YAML validation + 600 + rename from a temp file).
pub fn add_file_connection(path: &str) -> Result<FileConnection, AppError> {
    if config_env_override() {
        return Err(AppError::Config(
            "The config is overridden by QUERYFOLIO_CONFIG_YAML, so it cannot be saved".into(),
        ));
    }
    add_file_connection_in(&app_config_dir()?, path)
}

fn add_file_connection_in(dir: &std::path::Path, path: &str) -> Result<FileConnection, AppError> {
    let file = std::path::Path::new(path);
    let engine = file_connection_engine(file).ok_or_else(|| {
        AppError::Config(format!(
            "{path} is not a SQLite / DuckDB file (expected .sqlite, .sqlite3, .db or .duckdb)"
        ))
    })?;
    // The dialog only returns existing files, but writing a relative path or a vanished file
    // to the config would just leave a "connection that cannot connect", so reject it here
    if !file.is_absolute() || !file.is_file() {
        return Err(AppError::Config(format!("{path} is not an existing file")));
    }

    // Held from the read to the write so that a save from the Settings window or the text
    // editor in between is not overwritten by this append
    let _guard = crate::settings::lock_config_writes();
    let text = read_config_file_in(dir)?;
    let doc = parse_mapping(&text, "the config")?;
    // Duplicate detection is done on the effective config, with templates expanded and groups
    // flattened (so that connections inheriting engine / schema from a template, or with a
    // path written in host instead of schema, are also picked up as the same file).
    // A config whose servers is not a list is treated as empty, and the append side
    // (append_server_entry) turns it into an error
    let servers = doc
        .get("servers")
        .and_then(|v| v.as_sequence())
        .cloned()
        .unwrap_or_default();
    let templates = doc
        .get("server_templates")
        .and_then(|v| v.as_sequence())
        .cloned()
        .unwrap_or_default();
    let existing = parse_server_entries(&servers, &templates, "config")?;

    // If the same file is already registered with the same engine, return that connection
    // instead of adding it twice. An engine alias (sqlite3) is regarded as sqlite, as in
    // parse_engine in db.rs. Paths are compared by their real location with `..` and symlinks
    // resolved (so choosing the same file written differently does not create a duplicate).
    // Ones that cannot be resolved (the file an existing config points to does not exist,
    // etc.) are compared lexically
    let same_engine = |e: &str| {
        let e = e.to_ascii_lowercase();
        e == engine || (engine == "sqlite" && e == "sqlite3")
    };
    let canonical =
        |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let target = canonical(file);
    if let Some(server) = existing.iter().find(|s| {
        same_engine(&s.engine)
            && s.schema
                .as_deref()
                .or(s.host.as_deref())
                .map(|p| canonical(&expand_tilde(p)))
                .as_ref()
                == Some(&target)
    }) {
        return Ok(FileConnection {
            name: server.name.clone(),
            added: false,
        });
    }

    let base_name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());
    let names: std::collections::HashSet<&str> = existing.iter().map(|s| s.name.as_str()).collect();
    let name = unique_connection_name(&base_name, &names);

    let updated = append_server_entry(&text, &name, engine, path)?;
    write_config_file_unlocked(dir, &updated)?;
    Ok(FileConnection { name, added: true })
}

/// If base collides with an existing name, returns the first free one of `base (2)`, `base (3)`,
/// ...
fn unique_connection_name(base: &str, existing: &std::collections::HashSet<&str>) -> String {
    if !existing.contains(base) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base} ({n})"))
        .find(|candidate| !existing.contains(candidate.as_str()))
        .expect("an unused name always exists")
}

/// Returns the text of config.yml with one entry appended to the end of the servers list.
///
/// To preserve comments, key order and how other items are written, it adds lines without
/// rebuilding the YAML. The three shapes handled are:
/// - `servers: []` (the first-launch template) — replace that line with a block-style `servers:`
/// - `servers:` + a block-style list — add right after the last item of the list. The
///   indentation (position of `- `) matches the first existing item
/// - no servers key — add `servers:` itself at the end of the file
///
/// Other shapes (flow style `[...]` with content, anchors, etc.) are not rewritten by guessing;
/// it errors out and asks for manual editing. Finally, the result is re-parsed to confirm that
/// "exactly one entry was added to the end of servers and nothing else changed" (so a
/// misjudgment in the line-based logic does not save a broken config or an append at an
/// unintended position).
fn append_server_entry(
    text: &str,
    name: &str,
    engine: &str,
    schema: &str,
) -> Result<String, AppError> {
    let unsupported = || {
        AppError::Config(
            "Could not add the connection automatically because of how servers is written \
             in config.yml. Add it with Edit config.yml instead."
                .into(),
        )
    };
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    // Always write values in double quotes. A JSON string is also a valid YAML double-quoted
    // scalar, so it does not break even if the file name contains `: ` or `#`, newlines, or
    // Windows `\`
    let quote = |s: &str| serde_json::to_string(s).expect("a string always serializes");
    let entry = |indent: &str| {
        format!(
            "{indent}- name: {name}{newline}{indent}  engine: {engine}{newline}{indent}  schema: {schema}{newline}",
            name = quote(name),
            schema = quote(schema),
        )
    };

    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let content = |line: &str| line.trim_end_matches(['\r', '\n']).to_string();
    let servers_line = lines.iter().position(|line| {
        content(line)
            .strip_prefix("servers:")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    });

    let mut out = String::with_capacity(text.len() + 128);
    match servers_line {
        None => {
            out.push_str(text);
            if !text.is_empty() && !text.ends_with('\n') {
                out.push_str(newline);
            }
            out.push_str("servers:");
            out.push_str(newline);
            out.push_str(&entry("  "));
        }
        Some(index) => {
            let value = content(lines[index])["servers:".len()..].trim().to_string();
            let (value, comment) = match value.find('#') {
                Some(pos) => (
                    value[..pos].trim().to_string(),
                    Some(value[pos..].to_string()),
                ),
                None => (value, None),
            };
            let is_empty_flow = value
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .is_some_and(|inner| inner.trim().is_empty());
            if is_empty_flow {
                // Replace `servers: []` with block style (keep any trailing comment)
                out.extend(lines[..index].iter().copied());
                out.push_str("servers:");
                if let Some(comment) = comment {
                    out.push(' ');
                    out.push_str(&comment);
                }
                out.push_str(newline);
                out.push_str(&entry("  "));
                out.extend(lines[index + 1..].iter().copied());
            } else if value.is_empty() {
                // Block style. The list range = indented lines plus lines starting with `-`
                // (a sequence at indent 0). Blank lines and comment lines never extend the range,
                // regardless of indentation (as in the template, a comment explaining the next key
                // can
                // follow). If a `#` line inside a block scalar is misread, the final verification
                // rejects
                // it as a value difference
                let mut last = index;
                let mut indent: Option<String> = None;
                for (offset, line) in lines[index + 1..].iter().enumerate() {
                    let line = content(line);
                    let trimmed = line.trim_start();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    let indented = line.starts_with([' ', '\t']);
                    let is_item = trimmed == "-" || trimmed.starts_with("- ");
                    if !indented && !is_item {
                        break;
                    }
                    last = index + 1 + offset;
                    if indent.is_none() && is_item {
                        indent = Some(line[..line.len() - trimmed.len()].to_string());
                    }
                }
                out.extend(lines[..=last].iter().copied());
                if !out.ends_with('\n') {
                    out.push_str(newline);
                }
                out.push_str(&entry(indent.as_deref().unwrap_or("  ")));
                out.extend(lines[last + 1..].iter().copied());
            } else {
                return Err(unsupported());
            }
        }
    }

    // Verify the result of the append: exactly one entry added to the end of servers and nothing
    // else changed
    let before = parse_mapping(text, "the config")?;
    let after = parse_mapping(&out, "the updated config").map_err(|_| unsupported())?;
    let servers_of = |doc: &serde_yaml::Mapping| match doc.get("servers") {
        None | Some(serde_yaml::Value::Null) => Some(Vec::new()),
        Some(serde_yaml::Value::Sequence(list)) => Some(list.clone()),
        Some(_) => None,
    };
    let mut expected = servers_of(&before).ok_or_else(unsupported)?;
    let mut new_entry = serde_yaml::Mapping::new();
    new_entry.insert("name".into(), name.into());
    new_entry.insert("engine".into(), engine.into());
    new_entry.insert("schema".into(), schema.into());
    expected.push(serde_yaml::Value::Mapping(new_entry));
    let mut rest_before = before.clone();
    rest_before.remove("servers");
    let mut rest_after = after.clone();
    rest_after.remove("servers");
    if servers_of(&after) != Some(expected) || rest_before != rest_after {
        return Err(unsupported());
    }
    Ok(out)
}

/// Whether config_override_command is set.
/// Used to toggle menu items. false if the config cannot be read.
pub fn has_config_override_command() -> bool {
    AppConfig::load()
        .map(|c| c.override_command().unwrap_or(None).is_some())
        .unwrap_or(false)
}

/// Dotted paths of the values the fetched YAML overrides, without the two command keys, which
/// are ignored there (`AppConfig::apply_override`).
fn applied_override_keys(overrides: &serde_yaml::Mapping) -> Vec<String> {
    crate::settings::override_key_paths(overrides)
        .into_iter()
        .filter(|key| {
            key != CONFIG_OVERRIDE_COMMAND_KEY && key != CONFIG_OVERRIDE_WRITE_COMMAND_KEY
        })
        .collect()
}

/// Whether the override YAML can be saved from the app (config_override_write_command is set).
/// Used for the menu label. false if the config cannot be read.
pub fn has_config_override_write_command() -> bool {
    AppConfig::load()
        .map(|c| c.override_write_command().unwrap_or(None).is_some())
        .unwrap_or(false)
}

/// The override YAML as the editor shows it.
#[derive(Debug, Serialize)]
pub struct OverrideConfig {
    pub yaml: String,
    /// Whether it can be saved (config_override_write_command is set). Otherwise copy only
    pub can_save: bool,
    /// The config_override_command that returned `yaml`; a save must still read the same place
    pub read_command: String,
}

/// Runs config_override_command and returns the raw YAML it fetched, for the override editor.
/// Errors if unset.
///
/// It **intentionally does not go through** AppState's merged-config cache. This view is for
/// checking, editing and copying the current value in the storage location (1Password etc.),
/// so it fetches the latest each time rather than the cache taken at startup. The command
/// runs once per open (with 1Password, authentication may be required each time).
pub async fn fetch_override_config() -> Result<OverrideConfig, AppError> {
    let config = AppConfig::load()?;
    let command = required_override_command(&config)?;
    let can_save = config.override_write_command()?.is_some();
    Ok(OverrideConfig {
        yaml: run_source_command(&command).await?,
        can_save,
        read_command: command,
    })
}

fn required_override_command(config: &AppConfig) -> Result<String, AppError> {
    config.override_command()?.ok_or_else(|| {
        AppError::Config(format!(
            "The config has no {CONFIG_OVERRIDE_COMMAND_KEY}"
        ))
    })
}

/// Saves the edited override YAML through config_override_write_command. `original` and
/// `opened_with` are the text and the command `fetch_override_config` returned when the editor
/// was opened.
///
/// The app cannot see where the command writes to, so the save is checked from both sides with
/// config_override_command: nothing is written when the stored YAML is no longer `original`
/// (edited elsewhere, e.g. on another machine), and the save only succeeds when reading it back
/// returns the new text (a command that ignores stdin or writes to another item exits with 0).
pub async fn save_override_config(
    opened_with: &str,
    original: &str,
    content: &str,
) -> Result<(), AppError> {
    save_override_config_with(
        AppConfig::load()?,
        opened_with,
        original,
        content,
        Duration::from_secs(SOURCE_COMMAND_TIMEOUT_SECS),
    )
    .await
}

async fn save_override_config_with(
    mut config: AppConfig,
    opened_with: &str,
    original: &str,
    content: &str,
    write_timeout: Duration,
) -> Result<(), AppError> {
    let read_command = required_override_command(&config)?;
    let write_command = config.override_write_command()?.ok_or_else(|| {
        AppError::Config(format!(
            "The config has no {CONFIG_OVERRIDE_WRITE_COMMAND_KEY}, so the YAML cannot be saved"
        ))
    })?;

    // config.yml may have been edited outside the app meanwhile. Two places can hold the same
    // YAML, so comparing the text would not notice that this save goes to the other one
    if read_command != opened_with {
        return Err(AppError::Config(format!(
            "Not saved: {CONFIG_OVERRIDE_COMMAND_KEY} has changed since this window was opened. \
             Copy your text, then close and reopen this window"
        )));
    }

    // The whole connection list can live in this YAML, so a text that would leave the app
    // without connections is not stored
    let overrides = parse_mapping(content, "the edited YAML")?;
    config.apply_override(&overrides, read_command.clone());
    config.resolve_servers().map_err(|e| {
        AppError::Config(format!(
            "Not saved: the config would not load with this YAML: {e}"
        ))
    })?;

    // `op read` adds a line break of its own, so writing back what it printed would make the
    // stored text one line longer on every save
    let content = format!("{}\n", content.trim_end_matches(['\r', '\n']));
    // Only a `|+` block at the very end: its line breaks are part of the value, and neither the
    // text sent nor the comparisons below (same_yaml_text) keep their number
    let with_blank_line = format!("{content}\n");
    if parse_mapping(&content, "the edited YAML")? != overrides
        || parse_mapping(&with_blank_line, "the edited YAML")? != overrides
    {
        return Err(AppError::Config(
            "Not saved: the last value ends with line breaks that cannot be stored reliably. \
             Use `|` instead of `|+`, or put another key after it"
                .into(),
        ));
    }

    let current = run_source_command(&read_command)
        .await
        .map_err(|e| AppError::Config(format!("Not saved: {e}")))?;
    // Also the retry after a save whose outcome was unknown (timeout)
    if same_yaml_text(&current, &content) {
        return Ok(());
    }
    // The lossy decoding shows bytes that are not UTF-8 as U+FFFD; storing that would destroy them
    if current.contains(char::REPLACEMENT_CHARACTER) {
        return Err(AppError::Config(
            "Not saved: the stored YAML is not valid UTF-8 (or contains U+FFFD), \
             so it cannot be edited here without losing data"
                .into(),
        ));
    }
    if !same_yaml_text(&current, original) {
        return Err(AppError::Config(
            "Not saved: the stored YAML has changed since this window was opened. \
             Copy your text, then close and reopen this window to edit the latest version"
                .into(),
        ));
    }

    run_setting_command_with_input(
        &write_command,
        CONFIG_OVERRIDE_WRITE_COMMAND_KEY,
        write_timeout,
        Some(&content),
    )
    .await
    .map_err(|e| {
        AppError::Config(format!(
            "{e}\nThe YAML may or may not have been stored. Saving again checks the stored \
             text first"
        ))
    })?;

    let stored = run_source_command(&read_command).await.map_err(|e| {
        AppError::Config(format!(
            "{CONFIG_OVERRIDE_WRITE_COMMAND_KEY} finished, but the result could not be \
             read back: {e}"
        ))
    })?;
    if !same_yaml_text(&stored, &content) {
        return Err(AppError::Config(format!(
            "{CONFIG_OVERRIDE_WRITE_COMMAND_KEY} finished, but {CONFIG_OVERRIDE_COMMAND_KEY} \
             does not return the saved text. Check that both commands use the same place and \
             that the write command reads stdin. Your text is still in this window"
        )));
    }
    Ok(())
}

/// Compares two YAML texts, ignoring what the commands themselves add: trailing line breaks
/// (`op read` prints one) and CRLF (Windows tools; the editor works with LF).
fn same_yaml_text(a: &str, b: &str) -> bool {
    let normalize = |text: &str| text.replace("\r\n", "\n").trim_end_matches('\n').to_string();
    normalize(a) == normalize(b)
}

/// Runs a `config_override_command` typed into the Settings window (it does not have to be
/// saved yet) and returns how many values its YAML would override. **The values themselves are
/// never returned** (they are usually secrets); errors carry the command and stderr only,
/// as for every setting command (`run_setting_command`).
pub async fn test_override_command(command: &str) -> Result<usize, AppError> {
    crate::settings::validate_command(command).map_err(AppError::Config)?;
    let yaml = run_source_command(command.trim()).await?;
    let overrides = parse_mapping(&yaml, &format!("{CONFIG_OVERRIDE_COMMAND_KEY}: {command}"))?;
    Ok(applied_override_keys(&overrides).len())
}

/// A connection template as the Settings window lists it (read-only).
#[derive(Debug, Serialize, PartialEq)]
pub struct TemplateSummary {
    pub name: String,
    pub engine: Option<String>,
}

/// The query file folder of one connection, for the Settings window (read-only; `folder_name`
/// is a per-connection key and is edited with the connection).
#[derive(Debug, Serialize, PartialEq)]
pub struct FolderSummary {
    pub connection: String,
    pub folder: String,
    /// Whether the connection sets `folder_name` itself (otherwise the folder is derived)
    pub explicit: bool,
}

/// Everything the Settings window shows. Contains no secrets: the API key is only reported as
/// set / not set, and override values are only named (`overridden`), never included.
#[derive(Debug, Serialize)]
pub struct GeneralSettingsView {
    pub config_path: String,
    /// false while the config comes from QUERYFOLIO_CONFIG_YAML or the file cannot be parsed
    pub editable: bool,
    pub readonly_reason: Option<String>,
    /// Whether the file has comments that a save would drop
    pub has_comments: bool,
    pub backup_path: String,
    pub backup_exists: bool,
    pub local: crate::settings::LocalSettings,
    /// Dotted paths the override provides (read-only in the form)
    pub overridden: Vec<String>,
    /// Why the merged config could not be built (override command failure, etc.). The form still
    /// works on the local file, but cannot tell which keys the override provides
    pub override_error: Option<String>,
    /// Values in use right now (merged config), for the "currently" hints
    pub effective_default_limit: Option<u64>,
    pub effective_notify_long_query_seconds: Option<u64>,
    pub effective_sqlfiles_dir: Option<String>,
    pub templates: Vec<TemplateSummary>,
    pub folders: Vec<FolderSummary>,
}

impl AppConfig {
    /// See `override_keys`.
    pub fn override_keys(&self) -> &[String] {
        &self.override_keys
    }

    fn template_summaries(&self) -> Vec<TemplateSummary> {
        self.doc
            .get("server_templates")
            .and_then(|v| v.as_sequence())
            .map(|templates| {
                templates
                    .iter()
                    .filter_map(|t| t.as_mapping())
                    .filter_map(|t| {
                        let name = t.get("name")?.as_str()?.to_string();
                        let engine = t.get("engine").and_then(|v| v.as_str()).map(str::to_string);
                        Some(TemplateSummary { name, engine })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn folder_summaries(&self) -> Vec<FolderSummary> {
        // A broken servers list is reported by the connections pane; here it just lists nothing
        self.resolve_servers()
            .map(|servers| {
                servers
                    .iter()
                    .map(|s| FolderSummary {
                        connection: s.name.clone(),
                        folder: s.sqlfiles_folder_name(),
                        explicit: s
                            .folder_name
                            .as_deref()
                            .is_some_and(|f| !f.trim().is_empty()),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Keys the Settings window must treat as coming from `config_override_command`.
///
/// From the merged config when it could be built. When it could not, and the local file has
/// `config_override_command` (so the failure is most likely the command), which keys it would
/// provide is unknown: everything but the command is locked (`OVERRIDE_UNKNOWN_KEYS`). Without
/// the key the failure is something else (broken YAML, ...) and nothing is overridden.
pub fn settings_override_keys(merged: Result<&AppConfig, &AppError>) -> Vec<String> {
    match merged {
        Ok(config) => config.override_keys().to_vec(),
        Err(_) => {
            let has_command = AppConfig::load()
                .map(|local| local.doc.contains_key(CONFIG_OVERRIDE_COMMAND_KEY))
                .unwrap_or(false);
            if has_command {
                crate::settings::OVERRIDE_UNKNOWN_KEYS
                    .iter()
                    .map(|k| k.to_string())
                    .collect()
            } else {
                Vec::new()
            }
        }
    }
}

/// The local config file and its text, for the editors that rewrite it (the template is created
/// first if there is no file). Errors while the config comes from QUERYFOLIO_CONFIG_YAML.
pub fn local_config_text() -> Result<(PathBuf, String), AppError> {
    if config_env_override() {
        return Err(AppError::Config(
            "The config is overridden by QUERYFOLIO_CONFIG_YAML, so there is no file to edit"
                .into(),
        ));
    }
    let dir = app_config_dir()?;
    let text = read_config_file_in(&dir)?;
    Ok((config_path_in(&dir), text))
}

impl AppConfig {
    /// A top-level value of the (merged) config, as written.
    pub fn raw(&self, key: &str) -> Option<&serde_yaml::Value> {
        self.doc.get(key)
    }
}

/// Builds the Settings window's view from the local file and the (cached) merged config.
pub fn general_settings_view(
    merged: Result<&AppConfig, &AppError>,
) -> Result<GeneralSettingsView, AppError> {
    let (
        overridden,
        override_error,
        effective_default_limit,
        effective_notify_long_query_seconds,
        effective_sqlfiles_dir,
        templates,
        folders,
    ) = match merged {
        Ok(config) => (
            config.override_keys().to_vec(),
            None,
            Some(config.default_limit()),
            Some(config.notify_long_query_seconds()),
            config
                .resolve_sqlfiles_dir()
                .ok()
                .map(|p| p.display().to_string()),
            config.template_summaries(),
            config.folder_summaries(),
        ),
        Err(e) => (
            settings_override_keys(Err(e)),
            Some(e.to_string()),
            None,
            None,
            None,
            Vec::new(),
            Vec::new(),
        ),
    };
    let mut view = GeneralSettingsView {
        config_path: String::new(),
        editable: false,
        readonly_reason: None,
        has_comments: false,
        backup_path: String::new(),
        backup_exists: false,
        local: crate::settings::LocalSettings::default(),
        overridden,
        override_error,
        effective_default_limit,
        effective_notify_long_query_seconds,
        effective_sqlfiles_dir,
        templates,
        folders,
    };
    if config_env_override() {
        view.config_path = "(env QUERYFOLIO_CONFIG_YAML)".into();
        view.readonly_reason = Some(
            "The config comes from QUERYFOLIO_CONFIG_YAML, so there is no file to save to".into(),
        );
        if let Ok(yaml) = std::env::var("QUERYFOLIO_CONFIG_YAML") {
            if let Ok(doc) = crate::settings::parse_local(&yaml) {
                view.local = crate::settings::read_local_settings(&doc);
            }
        }
        return Ok(view);
    }
    let dir = app_config_dir()?;
    let text = read_config_file_in(&dir)?;
    let path = config_path_in(&dir);
    view.config_path = path.display().to_string();
    let target = crate::settings::resolve_write_target(&path).unwrap_or_else(|_| path.clone());
    let backup = crate::settings::backup_path_for(&target);
    view.backup_exists = backup.exists();
    view.backup_path = backup.display().to_string();
    view.has_comments = crate::settings::has_comments(&text);
    match crate::settings::parse_local(&text) {
        Ok(doc) => {
            view.local = crate::settings::read_local_settings(&doc);
            view.editable = true;
        }
        Err(e) => view.readonly_reason = Some(e.to_string()),
    }
    Ok(view)
}

/// Saves the Settings window's changes into the local config file.
pub fn save_general_settings(
    patch: &crate::settings::SettingsPatch,
    override_keys: &[String],
    allow_drop_comments: bool,
) -> Result<crate::settings::SaveOutcome, AppError> {
    if config_env_override() {
        return Err(AppError::Config(
            "The config is overridden by QUERYFOLIO_CONFIG_YAML, so it cannot be saved".into(),
        ));
    }
    let dir = app_config_dir()?;
    ensure_config_file_in(&dir)?;
    crate::settings::save_patch(
        &config_path_in(&dir),
        patch,
        override_keys,
        allow_drop_comments,
    )
}

/// Recursively merges the fetched YAML (over) into the local config (base). over takes precedence.
/// It descends and mixes only when both values are mappings; otherwise (scalars and
/// sequences) over replaces wholesale. Lists like servers are not merged element-wise
/// because there is no stable identity to decide which elements are "the same item"
/// (merging by name match would cause unintended partial application).
fn merge_mapping(base: &mut serde_yaml::Mapping, over: &serde_yaml::Mapping) {
    for (key, over_value) in over {
        match (base.get_mut(key), over_value) {
            (Some(serde_yaml::Value::Mapping(base_map)), serde_yaml::Value::Mapping(over_map)) => {
                merge_mapping(base_map, over_map);
            }
            _ => {
                base.insert(key.clone(), over_value.clone());
            }
        }
    }
}

fn parse_mapping(yaml_text: &str, source: &str) -> Result<serde_yaml::Mapping, AppError> {
    let doc: serde_yaml::Value = serde_yaml::from_str(yaml_text)
        .map_err(|e| AppError::Config(format!("Failed to parse YAML from {source}: {e}")))?;
    let mapping = doc.as_mapping().cloned().ok_or_else(|| {
        AppError::Config(format!("{source} is not a YAML mapping"))
    })?;
    reject_renamed_keys(&mapping, source)?;
    Ok(mapping)
}

/// Explicitly rejects the old key names (sql_servers / sql_server_templates).
/// Silently ignoring them would leave the state of just "no connections appear" with no clue
/// to the cause, so it returns an error that guides the rename.
fn reject_renamed_keys(doc: &serde_yaml::Mapping, source: &str) -> Result<(), AppError> {
    for (old, new) in [
        ("sql_servers", "servers"),
        ("sql_server_templates", "server_templates"),
    ] {
        let Some(value) = doc.get(old) else {
            continue;
        };
        let mut message = format!("'{old}' in {source} was renamed to '{new}'");
        if old == "sql_servers" {
            message.push_str(" (group entries use 'servers' too)");
            // The old format (sql_servers: {command|env|file: ...}) was abolished before the
            // rename.
            // Guiding only the rename would trip the user twice ("I fixed it to a list and it still
            // doesn't work"), so if the value is a mapping, also tell them where the source
            // declaration moved to
            if value.is_mapping() {
                message.push_str(&format!(
                    ". Source declarations (command / env / file) were also removed; \
                     write a list of server definitions and fetch secrets with the \
                     top-level {CONFIG_OVERRIDE_COMMAND_KEY}"
                ));
            }
        }
        return Err(AppError::Config(message));
    }
    Ok(())
}

/// Rejects old keys left in a server entry (inside or outside a group).
/// The top-level reject_renamed_keys does not reach nested positions, so each entry in
/// parse_server_entries goes through here.
fn reject_renamed_server_key(entry: &serde_yaml::Value, source: &str) -> Result<(), AppError> {
    let has_old_key = entry
        .as_mapping()
        .is_some_and(|m| m.contains_key("sql_servers"));
    if has_old_key {
        return Err(AppError::Config(format!(
            "'sql_servers' in a servers entry in {source} was renamed to 'servers'"
        )));
    }
    Ok(())
}

/// Parses the items of the servers list. Each item is one of:
/// - A server definition itself
/// - A group entry (group_name + a nested servers list).
///   Flattened into the nested servers, recording group_name on each server.
///   Recursion (a group inside a group) is forbidden (depth 1 only).
pub(crate) fn parse_server_entries(
    servers: &[serde_yaml::Value],
    templates: &[serde_yaml::Value],
    source: &str,
) -> Result<Vec<ServerConfig>, AppError> {
    let mut result = Vec::new();
    for entry_value in servers {
        let entry = entry_value.as_mapping().ok_or_else(|| {
            AppError::Config(format!("A servers entry in {source} is not a mapping"))
        })?;
        reject_renamed_server_key(entry_value, source)?;
        if !entry.contains_key("servers") {
            let mut server = parse_server_entry(entry_value, templates, source)?;
            server.color = validated_color(server.color.as_deref(), &server.name, source);
            result.push(server);
            continue;
        }

        // Group entry. Reject unknown keys so typos are not silently swallowed
        for (key, _) in entry {
            let key = key.as_str().unwrap_or_default();
            if key != "group_name" && key != "servers" && key != "color" {
                return Err(AppError::Config(format!(
                    "Unknown key '{key}' in a servers group entry in {source} \
                     (only group_name / servers / color are allowed)"
                )));
            }
        }
        let group_name = entry
            .get("group_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::Config(format!(
                    "A servers group entry in {source} requires a non-empty group_name"
                ))
            })?;
        // The group's color applies to its servers that have none of their own. Read leniently
        // like the server key, so a list / number is warned about instead of silently dropped
        let group_color = entry
            .get("color")
            .and_then(color_value_to_raw)
            .and_then(|raw| validated_color(Some(&raw), &format!("group '{group_name}'"), source));
        let grouped = entry
            .get("servers")
            .and_then(|v| v.as_sequence())
            .ok_or_else(|| {
                AppError::Config(format!(
                    "servers in group '{group_name}' in {source} must be a list"
                ))
            })?;
        for server_value in grouped {
            // Catch old keys left on servers inside a group here too. Letting them through would
            // have them dropped as an unknown field by ServerConfig, producing an unrelated error
            // such as `missing field \`name\``
            reject_renamed_server_key(server_value, source)?;
            let is_nested_group = server_value
                .as_mapping()
                .is_some_and(|m| m.contains_key("servers"));
            if is_nested_group {
                return Err(AppError::Config(format!(
                    "Nested groups are not allowed in group '{group_name}' in {source}"
                )));
            }
            let mut server = parse_server_entry(server_value, templates, source)?;
            server.group_name = Some(group_name.to_string());
            // Only a server without a color of its own takes the group's; an invalid own
            // color leaves it uncolored (it was set, just wrongly: do not paint it by surprise)
            server.color = match server.color.as_deref() {
                Some(raw) => validated_color(Some(raw), &server.name, source),
                None => group_color.clone(),
            };
            result.push(server);
        }
    }
    Ok(result)
}

/// The color of a server / group after validation. An invalid value is dropped (the connection
/// stays uncolored) with a warning on stderr rather than failing the whole config: a typo in a
/// cosmetic key must not take every connection away.
fn validated_color(raw: Option<&str>, owner: &str, source: &str) -> Option<String> {
    let raw = raw?;
    let normalized = crate::color::normalize_color(raw);
    if normalized.is_none() {
        eprintln!(
            "queryfolio: ignoring invalid color {raw:?} of {owner} in {source} \
             (use a CSS color name or #rrggbb)"
        );
    }
    normalized
}

fn parse_server_entry(
    server_value: &serde_yaml::Value,
    templates: &[serde_yaml::Value],
    source: &str,
) -> Result<ServerConfig, AppError> {
    let expanded = expand_template(server_value, templates)?;
    serde_yaml::from_value(expanded).map_err(|e| {
        AppError::Config(format!(
            "Failed to parse a servers entry in {source}: {e}"
        ))
    })
}

/// Runs config_override_command and returns stdout.
async fn run_source_command(command: &str) -> Result<String, AppError> {
    let stdout = run_setting_command(
        command,
        CONFIG_OVERRIDE_COMMAND_KEY,
        Duration::from_secs(SOURCE_COMMAND_TIMEOUT_SECS),
    )
    .await?;
    let stdout = String::from_utf8_lossy(&stdout).to_string();
    if stdout.trim().is_empty() {
        return Err(no_output_error(CONFIG_OVERRIDE_COMMAND_KEY, command));
    }
    Ok(stdout)
}

/// Runs the password_command of a connection and returns the password.
///
/// The password is stdout with only trailing `\r` / `\n` removed. Nothing else is touched:
/// RDS IAM auth tokens contain `&` `=` `%`, and a password may legitimately be or contain
/// spaces, so trimming or decoding would produce a different string.
///
/// **stdout never appears in error messages** (it is the password). Errors carry the command,
/// the exit code and stderr only.
pub async fn run_password_command(server_name: &str, command: &str) -> Result<String, AppError> {
    run_password_command_with_timeout(
        server_name,
        command,
        Duration::from_secs(SOURCE_COMMAND_TIMEOUT_SECS),
    )
    .await
}

async fn run_password_command_with_timeout(
    server_name: &str,
    command: &str,
    timeout: Duration,
) -> Result<String, AppError> {
    let setting = format!("password_command of server '{server_name}'");
    let stdout = run_setting_command(command, &setting, timeout).await?;
    // A lossy conversion would turn invalid bytes into U+FFFD and try a different password
    let stdout = String::from_utf8(stdout)
        .map_err(|_| AppError::Config(format!("{setting} printed non-UTF-8 output: {command}")))?;
    let password = stdout.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        return Err(no_output_error(&setting, command));
    }
    Ok(password.to_string())
}

fn no_output_error(setting: &str, command: &str) -> AppError {
    AppError::Config(format!("{setting} produced no output: {command}"))
}

/// Runs a command written in the config without any input (`run_setting_command_with_input`).
async fn run_setting_command(
    command: &str,
    setting: &str,
    timeout: Duration,
) -> Result<Vec<u8>, AppError> {
    run_setting_command_with_input(command, setting, timeout, None).await
}

/// Runs a command written in the config (config_override_command /
/// config_override_write_command / password_command) and returns its stdout. `setting` names the
/// setting in error messages. `input` is written to the command's stdin; stdout is then
/// discarded (a tool may print the item it stored) and the result is empty.
///
/// Splits into argv with shlex and runs without a shell. Even if shell metacharacters slip in
/// they are not interpreted, so there is no room for command injection. In exchange,
/// pipes, redirects and variable expansion are unavailable (a single command is assumed).
///
/// Error messages carry the command and stderr but **never stdout** (the stdout of
/// password_command is the password). Whether empty output is an error is up to the caller.
async fn run_setting_command_with_input(
    command: &str,
    setting: &str,
    timeout: Duration,
    input: Option<&str>,
) -> Result<Vec<u8>, AppError> {
    let argv = shlex::split(command).ok_or_else(|| {
        AppError::Config(format!(
            "Failed to parse {setting} (unbalanced quotes?): {command}"
        ))
    })?;
    if argv.is_empty() {
        return Err(AppError::Config(format!("{setting} is empty")));
    }

    let mut process = crate::exec_disclaimed::setting_command(&argv[0], &argv[1..]);
    process
        // The PATH of a GUI launched from Finder / Dock is minimal (/usr/bin:/bin etc.) and
        // Homebrew's op / aws etc. would not be found, so add the usual paths
        .env("PATH", supplemented_path())
        // Do not leave the child process behind when the future is dropped on timeout
        // (prevents an `op` hung waiting for authentication from becoming an orphan and being
        // launched multiple times by retries)
        .kill_on_drop(true);

    let output = tokio::time::timeout(timeout, async {
        let Some(input) = input else {
            return process.output().await;
        };
        #[cfg(unix)]
        process.process_group(0);
        let mut child = process
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        #[cfg(unix)]
        let mut group = KillGroupOnDrop(child.id());
        let stdin = child.stdin.take();
        // At the same time as reading stderr: a command that prints while it still reads would
        // otherwise block on a full pipe, and so would this side
        let write = async move {
            if let Some(mut stdin) = stdin {
                // Fails when the command exits without reading everything. Its exit code and the
                // caller's check of the result tell more than the broken pipe does
                let _ = stdin.write_all(input.as_bytes()).await;
                let _ = stdin.shutdown().await;
            }
        };
        let (_, output) = tokio::join!(write, child.wait_with_output());
        #[cfg(unix)]
        {
            group.0 = None;
        }
        output
    })
    .await
    .map_err(|_| {
        AppError::Config(format!(
            "{setting} timed out ({}s): {command} \
             (it may be hanging on 1Password or another auth prompt)",
            timeout.as_secs_f64()
        ))
    })?
    .map_err(|e| AppError::Config(format!("Failed to run {setting}: {command}: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::Config(format!(
            "{setting} exited with an error (code={:?}): {command}\nstderr: {}",
            output.status.code(),
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

/// Kills the process group of a write command that is abandoned (timeout). kill_on_drop reaches
/// only the process that was started; an `op` run by a script would go on and could store the old
/// text after a later save.
#[cfg(unix)]
struct KillGroupOnDrop(Option<u32>);

#[cfg(unix)]
impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        let Some(pid) = self.0.and_then(|pid| libc::pid_t::try_from(pid).ok()) else {
            return;
        };
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

/// Returns PATH with usual directories such as Homebrew's added.
fn supplemented_path() -> String {
    supplement_path(&std::env::var("PATH").unwrap_or_default())
}

pub(crate) fn supplement_path(base: &str) -> String {
    // What we add are the usual Unix directories, and the separator assumes `:`. The Windows PATH
    // is
    // `;`-separated, so joining with `:` as-is would turn the last element of PATH into a
    // nonexistent single element like `C:\last\entry:/opt/homebrew/bin` and lose it.
    // There is no directory worth adding on Windows either, so pass it through.
    if cfg!(windows) {
        return base.to_string();
    }
    let mut path = base.to_string();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let already = base.split(':').any(|p| p == extra);
        if !already {
            if !path.is_empty() {
                path.push(':');
            }
            path.push_str(extra);
        }
    }
    path
}

/// Makes a server entry with `template: <name>` inherit the server_templates entry of the
/// same name by shallow merge.
/// Keys specified on the server side override the same-named keys of the template.
fn expand_template(
    server_value: &serde_yaml::Value,
    templates: &[serde_yaml::Value],
) -> Result<serde_yaml::Value, AppError> {
    let server_map = server_value
        .as_mapping()
        .ok_or_else(|| AppError::Config("A servers entry is not a mapping".into()))?;

    let template_name = match server_map.get("template").and_then(|v| v.as_str()) {
        Some(name) => name.to_string(),
        None => return Ok(server_value.clone()),
    };

    let template = templates
        .iter()
        .filter_map(|t| t.as_mapping())
        .find(|t| {
            t.get("name").and_then(|v| v.as_str()) == Some(template_name.as_str())
        })
        .ok_or_else(|| {
            AppError::Config(format!(
                "Template '{template_name}' not found in server_templates"
            ))
        })?;

    let mut merged = template.clone();
    // The template's own name is not a server name, so remove it
    merged.remove("name");
    for (key, value) in server_map {
        if key.as_str() == Some("template") {
            continue;
        }
        merged.insert(key.clone(), value.clone());
    }
    Ok(serde_yaml::Value::Mapping(merged))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_from_yaml(yaml: &str) -> AppConfig {
        AppConfig {
            doc: parse_mapping(yaml, "test").unwrap(),
            source_path: None,
            applied_override: None,
            override_keys: Vec::new(),
        }
    }

    #[tokio::test]
    async fn test_inline_servers() {
        let config = config_from_yaml(
            r#"
servers:
  - name: dev-postgres
    description: "dev"
    engine: postgres
    host: localhost
    port: 5432
    schema: dev_db
    user: dev_user
    password: secret
"#,
        );
        let servers = config.resolve_servers().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "dev-postgres");
        assert_eq!(servers[0].port, Some(5432));
        assert!(servers[0].ssh_tunnel.is_none());
        assert!(servers[0].group_name.is_none());
    }

    #[tokio::test]
    async fn test_grouped_servers() {
        // Group entries are flattened and each server gets a group_name.
        // A mix of groups and directly written servers is also resolved in config order
        let config = config_from_yaml(
            r#"
servers:
  - group_name: production
    servers:
      - name: prod-main
        engine: mysql
        host: prod.example.com
      - name: prod-replica
        engine: mysql
        host: replica.example.com
  - name: standalone
    engine: sqlite
    schema: /tmp/x.db
  - group_name: development
    servers:
      - name: dev-db
        engine: postgres
        host: localhost
"#,
        );
        let servers = config.resolve_servers().unwrap();
        let summary: Vec<(&str, Option<&str>)> = servers
            .iter()
            .map(|s| (s.name.as_str(), s.group_name.as_deref()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("prod-main", Some("production")),
                ("prod-replica", Some("production")),
                ("standalone", None),
                ("dev-db", Some("development")),
            ]
        );
        // It also propagates to ConnectionInfo
        let info = ConnectionInfo::from(&servers[0]);
        assert_eq!(info.group_name.as_deref(), Some("production"));
    }

    #[tokio::test]
    async fn test_connection_color_is_validated_and_inherited_from_the_group() {
        // A server's own color wins over the group's; a group color fills in the rest; an
        // invalid value is dropped (uncolored) instead of failing the config; the value is
        // normalized (lowercase) so the frontend can use it as is
        let config = config_from_yaml(
            r##"
servers:
  - group_name: production
    color: "#B91C1C"
    servers:
      - name: prod-main
        engine: mysql
        host: prod.example.com
      - name: prod-replica
        engine: mysql
        host: replica.example.com
        color: Orange
      - name: prod-bad
        engine: mysql
        host: bad.example.com
        color: "rgb(1,2,3)"
      - name: prod-list
        engine: mysql
        host: list.example.com
        color: [red]
  - name: standalone
    engine: sqlite
    schema: /tmp/x.db
    color: teal
  - name: standalone-bad
    engine: sqlite
    schema: /tmp/y.db
    color: "red; background: url(x)"
  - name: standalone-number
    engine: sqlite
    schema: /tmp/z.db
    color: 123
  - group_name: development
    color: [not, a, color]
    servers:
      - name: dev-db
        engine: postgres
        host: localhost
"##,
        );
        let servers = config.resolve_servers().unwrap();
        let summary: Vec<(&str, Option<&str>)> = servers
            .iter()
            .map(|s| (s.name.as_str(), s.color.as_deref()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("prod-main", Some("#b91c1c")),
                ("prod-replica", Some("orange")),
                // An invalid own color does not fall back to the group's
                ("prod-bad", None),
                // A non-string value is invalid (warned about), not a config error
                ("prod-list", None),
                ("standalone", Some("teal")),
                ("standalone-bad", None),
                ("standalone-number", None),
                ("dev-db", None),
            ]
        );
        let info = ConnectionInfo::from(&servers[0]);
        assert_eq!(info.color.as_deref(), Some("#b91c1c"));
    }

    #[tokio::test]
    async fn test_group_entry_rejects_keys_other_than_name_servers_color() {
        let config = config_from_yaml(
            r#"
servers:
  - group_name: production
    colour: red
    servers:
      - name: prod-main
        engine: mysql
"#,
        );
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("colour"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn test_flat_entry_group_name_is_ignored() {
        // A group_name: directly under a server entry could bypass the group entry validation,
        // so it is not deserialized (it is ignored)
        let config = config_from_yaml(
            r#"
servers:
  - name: sneaky
    engine: sqlite
    schema: /tmp/x.db
    group_name: bypassed
"#,
        );
        let servers = config.resolve_servers().unwrap();
        assert!(servers[0].group_name.is_none());
    }

    #[tokio::test]
    async fn test_group_requires_non_empty_group_name() {
        let config = config_from_yaml(
            r#"
servers:
  - group_name: ""
    servers:
      - name: a
        engine: sqlite
        schema: /tmp/a.db
"#,
        );
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("group_name"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn test_group_rejects_nested_group() {
        let config = config_from_yaml(
            r#"
servers:
  - group_name: outer
    servers:
      - group_name: inner
        servers:
          - name: a
            engine: sqlite
            schema: /tmp/a.db
"#,
        );
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("Nested groups"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn test_group_rejects_unknown_key() {
        // Do not silently ignore typos in a group entry (servers: etc.)
        let config = config_from_yaml(
            r#"
servers:
  - group_name: g
    servers: []
    description: typo-extra-key
"#,
        );
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("Unknown key 'description'"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn test_group_with_template() {
        // Servers inside a group can also inherit server_templates
        let config = config_from_yaml(
            r#"
servers:
  - group_name: shared
    servers:
      - name: db-a
        template: base
        schema: a_db
server_templates:
  - name: base
    engine: mysql
    host: db.example.com
    port: 3306
    user: shared_user
"#,
        );
        let servers = config.resolve_servers().unwrap();
        assert_eq!(servers[0].name, "db-a");
        assert_eq!(servers[0].engine, "mysql");
        assert_eq!(servers[0].host.as_deref(), Some("db.example.com"));
        assert_eq!(servers[0].schema.as_deref(), Some("a_db"));
        assert_eq!(servers[0].group_name.as_deref(), Some("shared"));
    }

    #[tokio::test]
    async fn test_readonly_flag() {
        // readonly is optional (default false). Specifying true propagates to ConnectionInfo
        let config = config_from_yaml(
            r#"
servers:
  - name: writable-db
    engine: sqlite
    schema: /tmp/x.db
  - name: readonly-db
    engine: sqlite
    schema: /tmp/x.db
    readonly: true
"#,
        );
        let servers = config.resolve_servers().unwrap();
        assert!(!servers[0].readonly);
        assert!(servers[1].readonly);
        assert!(!ConnectionInfo::from(&servers[0]).readonly);
        assert!(ConnectionInfo::from(&servers[1]).readonly);
    }

    #[tokio::test]
    async fn test_connection_info_exposes_host_port_user_and_ssh() {
        // ConnectionInfo passes host/port/user and SSH tunnel info (secrets excluded) to the
        // frontend. Passwords and keys are not included.
        let config = config_from_yaml(
            r#"
servers:
  - name: tunneled-db
    engine: postgres
    host: 10.0.0.5
    port: 5432
    user: app_user
    password: db-secret
    schema: app_db
    ssh_tunnel:
      host: bastion.example.com
      port: 2222
      user: jump
      password: ssh-secret
      private_key_path: /home/me/.ssh/id_ed25519
"#,
        );
        let servers = config.resolve_servers().unwrap();
        let info = ConnectionInfo::from(&servers[0]);
        assert_eq!(info.host.as_deref(), Some("10.0.0.5"));
        assert_eq!(info.port, Some(5432));
        assert_eq!(info.user.as_deref(), Some("app_user"));
        assert!(info.has_ssh_tunnel);
        // Verify that secrets do not leak into the serialization
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("db-secret"));
        assert!(!json.contains("ssh-secret"));
        assert!(!json.contains("id_ed25519"));
        let ssh = info.ssh_tunnel.expect("ssh tunnel info");
        assert_eq!(ssh.host, "bastion.example.com");
        assert_eq!(ssh.port, 2222);
        assert_eq!(ssh.user, "jump");
    }

    #[tokio::test]
    async fn test_inline_with_template() {
        let config = config_from_yaml(
            r#"
servers:
  - template: shared-host
    name: app-db
    schema: app_db
  - template: shared-host
    name: log-db
    schema: log_db
    port: 3307
server_templates:
  - name: shared-host
    engine: mysql
    host: db.example.com
    port: 3306
    user: shared_user
    password: shared_password
"#,
        );
        let servers = config.resolve_servers().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].engine, "mysql");
        assert_eq!(servers[0].host.as_deref(), Some("db.example.com"));
        assert_eq!(servers[0].port, Some(3306));
        // A server-side specification overrides the template
        assert_eq!(servers[1].port, Some(3307));
    }

    /// For testing the path that fetches the override YAML via a command and recursively merges it
    /// into the config, builds the equivalent of load_merged from the local config + fetched YAML.
    /// (load_merged itself reads real files, so here we verify the merge part)
    fn merged_from(local_yaml: &str, fetched_yaml: &str) -> AppConfig {
        let mut config = config_from_yaml(local_yaml);
        let overrides = parse_mapping(fetched_yaml, "test override").unwrap();
        config.apply_override(&overrides, "test-command".to_string());
        config
    }

    /// Builds a config_override_command that just prints the given YAML as one line.
    ///
    /// Windows has no `/bin/echo`, so use cmd.exe's echo (these two tests run on the same OS as
    /// the release build = they run on Windows too).
    ///
    /// The key point is that the arguments contain no whitespace. With whitespace, std wraps the
    /// argument in quotes, and cmd.exe's echo prints the quotes as well, breaking the YAML. echo
    /// prints the arguments it receives joined by spaces, so letting shlex split them yields the
    /// same single line.
    /// Therefore the caller writes the YAML as a **double-quoted scalar** (a string containing
    /// `: ` cannot be written as a YAML plain scalar, but quoting it needs no backslash escapes,
    /// and shlex also splits it cleanly on whitespace).
    fn echo_command(yaml: &str) -> String {
        if cfg!(windows) {
            format!("cmd /c echo {yaml}")
        } else {
            format!("/bin/echo {yaml}")
        }
    }

    /// Goes through the real path of load_merged (load config -> run command -> merge).
    /// It uses QUERYFOLIO_CONFIG_YAML, so this is the only test in this process that touches env
    /// (other tests use config_from_yaml and do not read env).
    #[tokio::test]
    async fn test_load_merged_runs_command_and_merges_result() {
        let command = echo_command("default_limit: 7");
        std::env::set_var(
            "QUERYFOLIO_CONFIG_YAML",
            format!("servers: []\ndefault_limit: 500\nconfig_override_command: \"{command}\"\n"),
        );
        let config = AppConfig::load_merged().await.unwrap();
        std::env::remove_var("QUERYFOLIO_CONFIG_YAML");

        // The fetched YAML's values are applied, and the key itself has been dropped
        assert_eq!(config.default_limit(), 7);
        assert!(config.override_command().unwrap().is_none());
        assert!(config.info().unwrap().source.contains("echo"));
    }

    #[tokio::test]
    async fn test_override_command_is_executed_and_merged() {
        // Have echo print the override YAML and go through the same path as load_merged.
        // Write it in flow style to fit on one line (echo cannot emit newlines)
        let yaml = run_source_command(&echo_command(
            "servers: [{name: fetched, engine: sqlite, schema: /tmp/x.db}]",
        ))
        .await
        .unwrap();
        assert!(yaml.contains("fetched"));
    }

    #[test]
    fn test_override_replaces_servers_wholesale() {
        // servers is a list, so it is replaced wholesale rather than merged element-wise
        let config = merged_from(
            r#"
servers:
  - name: local-a
    engine: sqlite
    schema: /tmp/a.db
  - name: local-b
    engine: sqlite
    schema: /tmp/b.db
"#,
            r#"
servers:
  - name: fetched-only
    engine: sqlite
    schema: /tmp/c.db
"#,
        );
        let servers = config.resolve_servers().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "fetched-only");
    }

    #[test]
    fn test_override_can_set_any_top_level_key() {
        // Keys other than servers can be overridden too (the biggest difference from the old
        // format)
        let config = merged_from(
            "servers: []\ndefault_limit: 500\nsqlfiles_dir: ~/local\n",
            "default_limit: 42\n",
        );
        assert_eq!(config.default_limit(), 42);
        // Keys absent from the override YAML keep the local values
        assert!(config
            .resolve_sqlfiles_dir()
            .unwrap()
            .to_string_lossy()
            .ends_with("local"));
    }

    #[test]
    fn test_override_merges_mappings_recursively() {
        // Mappings are mixed recursively (the local model stays and only api_key is overridden)
        let config = merged_from(
            "servers: []\nai:\n  provider: openai\n  model: local-model\n  api_key: sk-local\n",
            "ai:\n  api_key: sk-fetched\n",
        );
        let ai = config.ai().unwrap();
        assert_eq!(ai.get("api_key").and_then(serde_yaml::Value::as_str), Some("sk-fetched"));
        assert_eq!(ai.get("model").and_then(serde_yaml::Value::as_str), Some("local-model"));
        assert_eq!(ai.get("provider").and_then(serde_yaml::Value::as_str), Some("openai"));
    }

    #[test]
    fn test_override_ai_wins_over_local_ai() {
        // Setup where the API key is kept on the 1Password side: the fetched YAML's ai takes
        // precedence
        let config = merged_from(
            "servers: []\nai:\n  api_key: sk-local\n",
            "ai:\n  api_key: sk-fetched\n",
        );
        let ai = config.ai().unwrap();
        assert_eq!(ai.get("api_key").and_then(serde_yaml::Value::as_str), Some("sk-fetched"));
    }

    #[test]
    fn test_local_ai_survives_without_override_ai() {
        let config = merged_from("servers: []\nai:\n  api_key: sk-local\n", "default_limit: 10\n");
        let ai = config.ai().unwrap();
        assert_eq!(ai.get("api_key").and_then(serde_yaml::Value::as_str), Some("sk-local"));
    }

    #[test]
    fn test_override_key_is_dropped_after_merge() {
        // Do not fetch recursively even if the fetched YAML has config_override_command
        let config = merged_from(
            "servers: []\nconfig_override_command: local-cmd\n",
            "config_override_command: fetched-cmd\nservers: []\n",
        );
        assert!(config.override_command().unwrap().is_none());
        // The applied command remains for the info display
        assert!(config.info().unwrap().source.contains("test-command"));
    }

    #[test]
    fn test_write_command_is_not_taken_from_the_fetched_yaml() {
        let config = merged_from(
            "servers: []\nconfig_override_command: r\nconfig_override_write_command: local\n",
            "config_override_write_command: fetched\ndefault_limit: 1\n",
        );
        assert!(config.override_write_command().unwrap().is_none());
        assert_eq!(config.override_keys(), ["default_limit"]);
    }

    #[test]
    fn test_invalid_override_write_command_is_error() {
        for (value, expected) in [("\"  \"", "is empty"), ("[op, read]", "must be a string")] {
            let config = config_from_yaml(&format!("config_override_write_command: {value}\n"));
            let err = config.override_write_command().unwrap_err().to_string();
            assert!(err.contains("config_override_write_command"), "{err}");
            assert!(err.contains(expected), "{err}");
        }
    }

    /// A file standing in for the place the YAML is kept (1Password etc.).
    #[cfg(unix)]
    struct Store(PathBuf);

    #[cfg(unix)]
    impl Store {
        fn new(name: &str, yaml: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "queryfolio-override-{name}-{}",
                std::process::id()
            ));
            std::fs::write(&path, yaml).unwrap();
            Self(path)
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.0).unwrap()
        }

        /// Local config that reads the store like `op read` (adds a line break) and writes with
        /// `write` (a shell script; `$F` is the store)
        fn config(&self, write: &str) -> AppConfig {
            let file = self.0.display();
            let mut config = config_from_yaml("servers: []\n");
            for (key, script) in [
                (CONFIG_OVERRIDE_COMMAND_KEY, "cat \"$F\"; echo"),
                (CONFIG_OVERRIDE_WRITE_COMMAND_KEY, write),
            ] {
                config.doc.insert(
                    key.into(),
                    format!("/bin/sh -c 'F={file}; {script}'").into(),
                );
            }
            config
        }

        async fn save(&self, write: &str, original: &str, content: &str) -> Result<(), String> {
            self.save_within(Duration::from_secs(60), write, original, content)
                .await
        }

        async fn save_within(
            &self,
            write_timeout: Duration,
            write: &str,
            original: &str,
            content: &str,
        ) -> Result<(), String> {
            let config = self.config(write);
            let opened_with = config.override_command().unwrap().unwrap();
            save_override_config_with(config, &opened_with, original, content, write_timeout)
                .await
                .map_err(|e| e.to_string())
        }
    }

    #[cfg(unix)]
    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_passes_the_yaml_unchanged_on_stdin() {
        // Arrange: characters a shell or an argument list would damage, and more text than a
        // pipe buffer holds while the command prints it all to stderr
        let store = Store::new("roundtrip", "default_limit: 1");
        let content = format!(
            "# $HOME `id` \"q\" 'q' \\n 日本語\npadding: {}\n",
            "x".repeat(300_000)
        );

        // Act
        store
            .save("tee \"$F\" >&2", "default_limit: 1\n", &content)
            .await
            .unwrap();

        // Assert
        assert_eq!(store.text(), content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_does_not_grow_by_a_line_each_time() {
        let store = Store::new("newline", "default_limit: 1");
        for n in 2..5 {
            // What the editor is opened with: the stored text plus the line break of the reader
            let shown = format!("{}\n", store.text());
            let edited = shown.replace(&format!(": {}", n - 1), &format!(": {n}"));
            store.save("cat > \"$F\"", &shown, &edited).await.unwrap();
            assert_eq!(store.text(), format!("default_limit: {n}\n"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_refuses_when_the_store_changed() {
        let store = Store::new("conflict", "default_limit: 99\n");
        let err = store
            .save("cat > \"$F\"", "default_limit: 1\n", "default_limit: 2\n")
            .await
            .unwrap_err();
        assert!(err.contains("has changed since"), "{err}");
        assert_eq!(store.text(), "default_limit: 99\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_retry_succeeds_when_already_stored() {
        // The earlier attempt was stored but looked like a failure; the write command must not
        // run again (it would fail here)
        let store = Store::new("retry", "default_limit: 2\n");
        store
            .save("exit 1", "default_limit: 1\n", "default_limit: 2\n")
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_detects_a_command_that_stores_nothing() {
        // Exits with 0 without reading stdin (also covers the broken pipe)
        let store = Store::new("ignored", "default_limit: 1\n");
        let content = format!("default_limit: 2\npadding: {}\n", "x".repeat(300_000));
        let err = store
            .save("true", "default_limit: 1\n", &content)
            .await
            .unwrap_err();
        assert!(err.contains("does not return the saved text"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_reports_a_failing_command() {
        let store = Store::new("fails", "default_limit: 1\n");
        let err = store
            .save(
                "cat; echo no such item >&2; exit 4",
                "default_limit: 1\n",
                "default_limit: 2\nai: {api_key: sk-hunter2}\n",
            )
            .await
            .unwrap_err();
        assert!(err.contains("config_override_write_command"), "{err}");
        assert!(err.contains("no such item"), "{err}");
        assert!(!err.contains("sk-hunter2"), "{err}");
        assert_eq!(store.text(), "default_limit: 1\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_timeout_says_the_outcome_is_unknown() {
        let store = Store::new("timeout", "default_limit: 1\n");
        let err = store
            .save_within(
                Duration::from_millis(200),
                "exec sleep 10",
                "default_limit: 1\n",
                "default_limit: 2\n",
            )
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(err.contains("may or may not have been stored"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_timeout_stops_what_the_command_started() {
        // Arrange: a child of the command stores the text after the timeout. `started` proves
        // that it was running by then
        let store = Store::new("orphan", "default_limit: 1\n");
        let started = Store::new("orphan-started", "");
        let write = format!(
            "(echo up > \"{}\"; sleep 4; echo late > \"$F\") & wait",
            started.0.display()
        );

        // Act
        let err = store
            .save_within(
                Duration::from_secs(2),
                &write,
                "default_limit: 1\n",
                "default_limit: 2\n",
            )
            .await
            .unwrap_err();
        tokio::time::sleep(Duration::from_secs(4)).await;

        // Assert
        assert!(err.contains("timed out"), "{err}");
        assert_eq!(started.text(), "up\n");
        assert_eq!(store.text(), "default_limit: 1\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_refuses_when_the_read_command_changed() {
        // Both places hold the same text, so only the command tells them apart
        let store = Store::new("moved", "default_limit: 1\n");
        let err = save_override_config_with(
            store.config("cat > \"$F\""),
            "op read op://other/item/field",
            "default_limit: 1\n",
            "default_limit: 2\n",
            Duration::from_secs(60),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("config_override_command has changed"), "{err}");
        assert_eq!(store.text(), "default_limit: 1\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_refuses_line_breaks_that_belong_to_the_value() {
        let store = Store::new("keep", "note: |+\n  text\n\n");
        let write = "cat > \"$F\"";
        // Removing the blank line changes the value, but the stored text only differs at its end
        let err = store
            .save(write, "note: |+\n  text\n\n\n", "note: |+\n  text\n")
            .await
            .unwrap_err();
        assert!(err.contains("ends with line breaks"), "{err}");
        std::fs::write(&store.0, "default_limit: 1\n").unwrap();
        let err = store
            .save(write, "default_limit: 1\n", "note: |+\n  text\n\n\n")
            .await
            .unwrap_err();
        assert!(err.contains("ends with line breaks"), "{err}");
        assert_eq!(store.text(), "default_limit: 1\n");
        // Blank lines after an ordinary value mean nothing
        store
            .save(write, "default_limit: 1\n", "note: text\n\n\n")
            .await
            .unwrap();
        assert_eq!(store.text(), "note: text\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_does_not_destroy_bytes_that_are_not_utf8() {
        let store = Store::new("bytes", "");
        let bytes = b"default_limit: 1 # \xff\n";
        std::fs::write(&store.0, bytes).unwrap();
        let shown = String::from_utf8_lossy(bytes).to_string();
        let err = store
            .save("cat > \"$F\"", &shown, &shown.replace('1', "2"))
            .await
            .unwrap_err();
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert_eq!(std::fs::read(&store.0).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_override_command_test_does_not_count_the_ignored_command_keys() {
        let count = test_override_command(
            "/usr/bin/printf 'default_limit: 1\\nconfig_override_command: a\\nconfig_override_write_command: b\\n'",
        )
        .await
        .unwrap();
        assert_eq!(count, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_rejects_yaml_that_would_break_the_config() {
        let store = Store::new("invalid", "default_limit: 1\n");
        for content in [
            "",
            "a: [",
            "- list\n",
            "sql_servers: []\n",
            "servers: {name: x}\n",
            "servers:\n  - engine: mysql\n",
        ] {
            let result = store
                .save("cat > \"$F\"", "default_limit: 1\n", content)
                .await;
            assert!(result.is_err(), "{content:?}");
            assert_eq!(store.text(), "default_limit: 1\n", "{content:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_override_needs_the_write_command() {
        let store = Store::new("unset", "default_limit: 1\n");
        let mut config = store.config("true");
        config.doc.remove(CONFIG_OVERRIDE_WRITE_COMMAND_KEY);
        let opened_with = config.override_command().unwrap().unwrap();
        let err = save_override_config_with(
            config,
            &opened_with,
            "default_limit: 1\n",
            "default_limit: 2\n",
            Duration::from_secs(60),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("no config_override_write_command"), "{err}");
    }

    #[test]
    fn test_no_override_command_reports_inline() {
        let config = config_from_yaml("servers: []\n");
        assert!(config.override_command().unwrap().is_none());
        assert_eq!(config.info().unwrap().source, "inline");
    }

    #[test]
    fn test_override_command_is_read_from_config() {
        let config = config_from_yaml("servers: []\nconfig_override_command: op read x\n");
        assert_eq!(config.override_command().unwrap().as_deref(), Some("op read x"));
        assert!(config.info().unwrap().source.contains("op read x"));
    }

    #[test]
    fn test_blank_override_command_is_error() {
        // If an empty string were silently treated as "unset", you would not notice that the
        // override has no effect and the app is running on the local config
        let config = config_from_yaml("servers: []\nconfig_override_command: \"   \"\n");
        let err = config.override_command().unwrap_err().to_string();
        assert!(err.contains("is empty"));
    }

    #[test]
    fn test_non_string_override_command_is_error() {
        // Type errors are not tolerated, including when the old format's mapping shape was written
        for yaml in [
            "servers: []\nconfig_override_command: 123\n",
            "servers: []\nconfig_override_command:\n  command: op read x\n",
        ] {
            let config = config_from_yaml(yaml);
            let err = config.override_command().unwrap_err().to_string();
            assert!(err.contains("must be a string"), "unexpected error: {err}");
        }
    }

    #[test]
    fn test_old_servers_source_declaration_explains_migration() {
        // Tell users who upgraded with the old-format config where to migrate to
        let config = config_from_yaml("servers:\n  file: ~/secrets/servers.yaml\n");
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("config_override_command"), "unexpected error: {err}");
    }

    #[test]
    fn test_servers_mapping_is_rejected() {
        // Do not support an old-format source declaration even if only its key was renamed
        let config = config_from_yaml("servers:\n  command: op read x\n");
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("must be a list"));
    }

    #[test]
    fn test_renamed_keys_are_rejected_with_guidance() {
        // sql_servers / sql_server_templates have been renamed to servers / server_templates.
        // Silently ignoring them would give zero connections with no clue to the cause, so it
        // errors
        let err = parse_mapping("sql_servers: []\n", "test").unwrap_err().to_string();
        assert!(err.contains("renamed to 'servers'"), "unexpected error: {err}");

        let err = parse_mapping("servers: []\nsql_server_templates: []\n", "test")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("renamed to 'server_templates'"),
            "unexpected error: {err}"
        );
        // Templates cannot be written in a group entry, so do not add that note
        assert!(!err.contains("group entries"), "unexpected error: {err}");
    }

    #[test]
    fn test_old_source_declaration_under_old_key_explains_migration() {
        // Old key + old-format source declaration. Guiding only the rename would trip the user
        // twice ("I fixed it to a list and it still doesn't work"), so also tell them where to
        // migrate
        let err = parse_mapping("sql_servers:\n  file: ~/secrets/servers.yaml\n", "test")
            .unwrap_err()
            .to_string();
        assert!(err.contains("renamed to 'servers'"), "unexpected error: {err}");
        assert!(
            err.contains(CONFIG_OVERRIDE_COMMAND_KEY),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_renamed_key_in_group_entry_is_rejected() {
        let config = config_from_yaml(
            "\
servers:
  - group_name: Production
    sql_servers:
      - name: a
        engine: sqlite
        schema: /tmp/a.db
",
        );
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("renamed to 'servers'"), "unexpected error: {err}");
    }

    #[test]
    fn test_renamed_key_inside_a_group_is_rejected() {
        // Old keys left on servers inside a group. ServerConfig silently drops unknown fields,
        // so without rejecting them an unrelated error would result
        let config = config_from_yaml(
            "\
servers:
  - group_name: Production
    servers:
      - group_name: Nested
        sql_servers:
          - name: a
            engine: sqlite
            schema: /tmp/a.db
",
        );
        let err = config.resolve_servers().unwrap_err().to_string();
        assert!(err.contains("renamed to 'servers'"), "unexpected error: {err}");
    }

    #[test]
    fn test_notify_long_query_seconds() {
        let config = config_from_yaml("servers: []\n");
        assert_eq!(config.notify_long_query_seconds(), 20);
        let config = config_from_yaml("servers: []\nnotify_long_query_seconds: 45\n");
        assert_eq!(config.notify_long_query_seconds(), 45);
        let config = config_from_yaml("servers: []\nnotify_long_query_seconds: 0\n");
        assert_eq!(config.notify_long_query_seconds(), 0);
        let config = config_from_yaml("servers: []\nnotify_long_query_seconds: soon\n");
        assert_eq!(config.notify_long_query_seconds(), 20);
    }

    #[test]
    fn test_default_limit() {
        let config = config_from_yaml("servers: []\n");
        assert_eq!(config.default_limit(), 500);
        let config = config_from_yaml("servers: []\ndefault_limit: 100\n");
        assert_eq!(config.default_limit(), 100);
        let config = config_from_yaml("servers: []\ndefault_limit: 0\n");
        assert_eq!(config.default_limit(), 0);
    }

    #[test]
    fn test_sqlfiles_dir_default_and_custom() {
        let config = config_from_yaml("servers: []\n");
        let default_dir = config.resolve_sqlfiles_dir().unwrap();
        assert!(default_dir.ends_with(".config/queryfolio/sqlfiles"));

        let config = config_from_yaml("servers: []\nsqlfiles_dir: ~/my-queries\n");
        let custom = config.resolve_sqlfiles_dir().unwrap();
        assert_eq!(custom, dirs::home_dir().unwrap().join("my-queries"));

        // A relative path is based on the config directory, not cwd (independent of the process).
        // Because the CLI (the writing side) and the running instance (the opening side) have
        // different cwds.
        let config = config_from_yaml("servers: []\nsqlfiles_dir: my-queries\n");
        let relative = config.resolve_sqlfiles_dir().unwrap();
        assert_eq!(relative, app_config_dir().unwrap().join("my-queries"));

        let config = config_from_yaml("servers: []\nsqlfiles_dir: ./a/../b\n");
        let relative = config.resolve_sqlfiles_dir().unwrap();
        assert_eq!(relative, app_config_dir().unwrap().join("./a/../b"));
    }

    #[test]
    fn test_ensure_config_file_in() {
        let dir = std::env::temp_dir().join(format!(
            "queryfolio-ensure-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        // If absent, create it and return Some(path)
        let created = ensure_config_file_in(&dir).unwrap();
        assert!(created.is_some());
        assert!(dir.join("config.yml").exists());

        // A new file is created with 600 (not the umask-dependent 644)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("config.yml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // If it already exists, None (do not overwrite)
        assert!(ensure_config_file_in(&dir).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// If an existing config.yml was left with loose permissions (644), ensure_config_file_in
    /// at startup tightens it to 600 (contents unchanged).
    #[cfg(unix)]
    #[test]
    fn test_ensure_config_file_in_tightens_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "queryfolio-ensure-perm-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Simulate an existing file created by hand with 644, readable by other users
        let path = dir.join("config.yml");
        std::fs::write(&path, "servers: []\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        // It already exists, so None is returned while the permissions are tightened to 600
        assert!(ensure_config_file_in(&dir).unwrap().is_none());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Contents are not rewritten
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "servers: []\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// If config.yml is a directory, tighten does not change the permissions
    /// (setting 600 would drop the search bit and make it inaccessible, so leave it alone).
    #[cfg(unix)]
    #[test]
    fn test_tighten_config_permissions_skips_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "queryfolio-tighten-dir-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // Create a directory named config.yml (an abnormal state)
        let as_dir = dir.join("config.yml");
        std::fs::create_dir_all(&as_dir).unwrap();
        std::fs::set_permissions(&as_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        tighten_config_permissions(&as_dir).unwrap();

        // The directory's permissions are unchanged (not set to 600)
        let mode = std::fs::metadata(&as_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reading and writing in the config editor. If absent, creates the template and then reads;
    /// what was saved can be read back as-is.
    #[test]
    fn test_read_write_config_file_in() {
        let dir = std::env::temp_dir().join(format!(
            "queryfolio-editor-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        // Even with no file, the template is created and can be read
        let initial = read_config_file_in(&dir).unwrap();
        assert!(initial.contains("servers"));

        let edited = "servers:\n  - name: edited\n    engine: sqlite\n    schema: /tmp/a.db\n";
        let saved_path = write_config_file_in(&dir, edited).unwrap();
        assert_eq!(saved_path, dir.join("config.yml").display().to_string());
        assert_eq!(read_config_file_in(&dir).unwrap(), edited);
        // No temp file is left behind
        assert!(!dir.join("config.yml.tmp").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Broken YAML is refused on save and the existing config is kept.
    #[test]
    fn test_write_config_file_in_rejects_invalid_yaml() {
        let dir = std::env::temp_dir().join(format!(
            "queryfolio-editor-invalid-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let valid = "servers: []\n";
        write_config_file_in(&dir, valid).unwrap();

        // Content that cannot be parsed as a mapping
        assert!(write_config_file_in(&dir, "servers: [\n").is_err());
        // Valid YAML but not a mapping
        assert!(write_config_file_in(&dir, "- just\n- a list\n").is_err());
        // The existing content is not broken
        assert_eq!(read_config_file_in(&dir).unwrap(), valid);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// On save it is always written with 600 (both new files and tightening loose existing
    /// permissions).
    #[cfg(unix)]
    #[test]
    fn test_write_config_file_in_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "queryfolio-editor-perm-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        // A new file gets 600
        write_config_file_in(&dir, "servers: []\n").unwrap();
        let path = dir.join("config.yml");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Even if the existing permissions are loose (640), save tightens them to 600
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_config_file_in(&dir, "servers: []\n# edited\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Even when config.yaml (extension yaml) is in use, save to that file.
    #[test]
    fn test_write_config_file_in_keeps_yaml_extension() {
        let dir = std::env::temp_dir().join(format!(
            "queryfolio-editor-yaml-ext-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), "servers: []\n").unwrap();

        let edited = "servers: []\n# edited\n";
        let saved_path = write_config_file_in(&dir, edited).unwrap();
        assert_eq!(saved_path, dir.join("config.yaml").display().to_string());
        assert!(!dir.join("config.yml").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("config.yaml")).unwrap(),
            edited
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Resolves the text after the append into a list of (name, engine, schema, group_name).
    fn resolved_servers(yaml: &str) -> Vec<(String, String, Option<String>, Option<String>)> {
        config_from_yaml(yaml)
            .resolve_servers()
            .unwrap()
            .into_iter()
            .map(|s| (s.name, s.engine, s.schema, s.group_name))
            .collect()
    }

    /// Appending to the first-launch template (`servers: []`) replaces that line with block
    /// style, and all surrounding comments are kept.
    #[test]
    fn test_append_server_entry_replaces_empty_servers() {
        let updated =
            append_server_entry(CONFIG_TEMPLATE, "a.sqlite3", "sqlite", "/data/a.sqlite3").unwrap();
        assert!(updated.contains(
            "servers:\n  - name: \"a.sqlite3\"\n    engine: sqlite\n    schema: \"/data/a.sqlite3\"\n"
        ));
        assert!(!updated.contains("servers: []"));
        // Not a single comment line is lost
        for line in CONFIG_TEMPLATE.lines().filter(|l| l.starts_with('#')) {
            assert!(updated.contains(line), "lost comment: {line}");
        }
        assert_eq!(
            resolved_servers(&updated),
            vec![(
                "a.sqlite3".to_string(),
                "sqlite".to_string(),
                Some("/data/a.sqlite3".to_string()),
                None
            )]
        );
    }

    /// `servers: []` with a trailing comment is also replaced, keeping the comment.
    #[test]
    fn test_append_server_entry_keeps_trailing_comment_of_empty_servers() {
        let text = "default_limit: 100\nservers: [ ]  # none yet\nsqlfiles_dir: ~/q\n";
        let updated = append_server_entry(text, "x.duckdb", "duckdb", "/x.duckdb").unwrap();
        assert_eq!(
            updated,
            "default_limit: 100\nservers: # none yet\n  - name: \"x.duckdb\"\n    engine: duckdb\n    schema: \"/x.duckdb\"\nsqlfiles_dir: ~/q\n"
        );
    }

    /// If servers already exists, add right after the last item. Match the indentation of the
    /// existing items; the positions of following keys and explanatory comments do not change.
    #[test]
    fn test_append_server_entry_after_existing_servers() {
        let text = "# head\nservers:\n    - name: pg  # main db\n      engine: postgres\n      host: localhost\n\n    # - name: old\n    - name: local\n      engine: sqlite\n      schema: ~/a.db\n\n# about ai\nai:\n  provider: openai\n";
        let updated = append_server_entry(text, "b.db", "sqlite", "/b.db").unwrap();
        assert_eq!(
            updated,
            "# head\nservers:\n    - name: pg  # main db\n      engine: postgres\n      host: localhost\n\n    # - name: old\n    - name: local\n      engine: sqlite\n      schema: ~/a.db\n    - name: \"b.db\"\n      engine: sqlite\n      schema: \"/b.db\"\n\n# about ai\nai:\n  provider: openai\n"
        );
        let names: Vec<String> = resolved_servers(&updated)
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(names, vec!["pg", "local", "b.db"]);
    }

    /// Indented comments after the list are regarded as the explanation of the next key, and the
    /// entry is added before them. If the range is misread because of a `#` line inside a block
    /// scalar, it errors without writing.
    #[test]
    fn test_append_server_entry_indented_comment_before_next_key() {
        let text = "servers:\n  - name: a\n    engine: sqlite\n    schema: /a.db\n  # AI settings\nai:\n  provider: openai\n";
        let updated = append_server_entry(text, "b.db", "sqlite", "/b.db").unwrap();
        assert_eq!(
            updated,
            "servers:\n  - name: a\n    engine: sqlite\n    schema: /a.db\n  - name: \"b.db\"\n    engine: sqlite\n    schema: \"/b.db\"\n  # AI settings\nai:\n  provider: openai\n"
        );

        let block = "servers:\n  - name: a\n    engine: sqlite\n    description: |\n      foo\n      # bar\n";
        let err = append_server_entry(block, "b.db", "sqlite", "/b.db")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Edit config.yml"), "{err}");
    }

    /// Can also add to a list where `- ` is in the same column as the key (a sequence at indent 0).
    #[test]
    fn test_append_server_entry_zero_indent_sequence() {
        let text = "servers:\n- name: pg\n  engine: postgres\n  host: h\ndefault_limit: 10\n";
        let updated = append_server_entry(text, "c.db", "sqlite", "/c.db").unwrap();
        assert_eq!(
            updated,
            "servers:\n- name: pg\n  engine: postgres\n  host: h\n- name: \"c.db\"\n  engine: sqlite\n  schema: \"/c.db\"\ndefault_limit: 10\n"
        );
    }

    /// With group-style servers, add at the end of the top level, not inside a group
    /// (it appears last in the list as a connection outside any group).
    #[test]
    fn test_append_server_entry_with_groups() {
        let text = "servers:\n  - group_name: prod\n    servers:\n      - name: p1\n        engine: postgres\n        host: h\n  - group_name: dev\n    servers:\n      - name: d1\n        engine: sqlite\n        schema: ~/d.db\n";
        let updated = append_server_entry(text, "e.duckdb", "duckdb", "/e.duckdb").unwrap();
        assert!(updated.ends_with(
            "        schema: ~/d.db\n  - name: \"e.duckdb\"\n    engine: duckdb\n    schema: \"/e.duckdb\"\n"
        ));
        assert_eq!(
            resolved_servers(&updated),
            vec![
                ("p1".into(), "postgres".into(), None, Some("prod".into())),
                (
                    "d1".into(),
                    "sqlite".into(),
                    Some("~/d.db".into()),
                    Some("dev".into())
                ),
                (
                    "e.duckdb".into(),
                    "duckdb".into(),
                    Some("/e.duckdb".into()),
                    None
                ),
            ]
        );
    }

    /// If there is no servers key, add it at the end. Does not break even without a trailing
    /// newline.
    #[test]
    fn test_append_server_entry_without_servers_key() {
        let updated = append_server_entry("default_limit: 5", "f.db", "sqlite", "/f.db").unwrap();
        assert_eq!(
            updated,
            "default_limit: 5\nservers:\n  - name: \"f.db\"\n    engine: sqlite\n    schema: \"/f.db\"\n"
        );
    }

    /// Even if the last item's line has no newline (end of file), add without joining the lines.
    #[test]
    fn test_append_server_entry_without_trailing_newline() {
        let text = "servers:\n  - name: pg\n    engine: postgres";
        let updated = append_server_entry(text, "g.db", "sqlite", "/g.db").unwrap();
        assert_eq!(
            updated,
            "servers:\n  - name: pg\n    engine: postgres\n  - name: \"g.db\"\n    engine: sqlite\n    schema: \"/g.db\"\n"
        );
    }

    /// Add to a CRLF file with CRLF.
    #[test]
    fn test_append_server_entry_keeps_crlf() {
        let text = "# c\r\nservers: []\r\n";
        let updated = append_server_entry(text, "h.db", "sqlite", "/h.db").unwrap();
        assert_eq!(
            updated,
            "# c\r\nservers:\r\n  - name: \"h.db\"\r\n    engine: sqlite\r\n    schema: \"/h.db\"\r\n"
        );
    }

    /// Names and paths containing characters special in YAML can also be read back as the exact
    /// values.
    #[test]
    fn test_append_server_entry_quotes_special_characters() {
        let name = "a: b # c \"d\" 'e'.db";
        let path = "C:\\Users\\me\\#data: x.db";
        let updated = append_server_entry("servers: []\n", name, "sqlite", path).unwrap();
        assert_eq!(
            resolved_servers(&updated),
            vec![(
                name.to_string(),
                "sqlite".to_string(),
                Some(path.to_string()),
                None
            )]
        );
    }

    /// Shapes that cannot be safely appended line by line, such as flow style with content or
    /// anchors, error out without being rewritten.
    #[test]
    fn test_append_server_entry_rejects_unsupported_forms() {
        for text in [
            "servers: [{name: a, engine: sqlite, schema: /a.db}]\n",
            "servers: &s\n  - name: a\n    engine: sqlite\n",
            "servers:\n  [\n    {name: a, engine: sqlite}\n  ]\n",
        ] {
            let err = append_server_entry(text, "z.db", "sqlite", "/z.db")
                .unwrap_err()
                .to_string();
            assert!(err.contains("Edit config.yml"), "{text}: {err}");
        }
    }

    #[test]
    fn test_unique_connection_name() {
        let existing: std::collections::HashSet<&str> =
            ["a.db", "a.db (2)", "b.db"].into_iter().collect();
        assert_eq!(unique_connection_name("c.db", &existing), "c.db");
        assert_eq!(unique_connection_name("b.db", &existing), "b.db (2)");
        assert_eq!(unique_connection_name("a.db", &existing), "a.db (3)");
    }

    #[test]
    fn test_file_connection_engine() {
        let engine = |p: &str| file_connection_engine(std::path::Path::new(p));
        assert_eq!(engine("/a/x.sqlite"), Some("sqlite"));
        assert_eq!(engine("/a/x.SQLITE3"), Some("sqlite"));
        assert_eq!(engine("/a/x.db"), Some("sqlite"));
        assert_eq!(engine("/a/x.duckdb"), Some("duckdb"));
        assert_eq!(engine("/a/x.csv"), None);
        assert_eq!(engine("/a/noext"), None);
    }

    fn add_file_test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "queryfolio-add-file-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        dir
    }

    /// Adding from a state with no config file creates the template and then appends.
    /// A connection with the same name (including inside groups) gets a sequence number, and
    /// nothing is appended for the same file.
    #[test]
    fn test_add_file_connection_in() {
        let dir = add_file_test_dir("flow");
        let db = dir.join("data").join("sales.sqlite3");
        std::fs::write(&db, b"").unwrap();
        let db_path = db.display().to_string();

        let first = add_file_connection_in(&dir, &db_path).unwrap();
        assert_eq!(
            first,
            FileConnection {
                name: "sales.sqlite3".into(),
                added: true
            }
        );
        let text = std::fs::read_to_string(dir.join("config.yml")).unwrap();
        assert!(text.starts_with("# Queryfolio config file"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("config.yml"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Choosing the same file again does not add it twice
        let again = add_file_connection_in(&dir, &db_path).unwrap();
        assert_eq!(
            again,
            FileConnection {
                name: "sales.sqlite3".into(),
                added: false
            }
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("config.yml")).unwrap(),
            text
        );

        // A same-named file in a different directory is added with a sequence number
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let other = dir.join("other").join("sales.sqlite3");
        std::fs::write(&other, b"").unwrap();
        let second = add_file_connection_in(&dir, &other.display().to_string()).unwrap();
        assert_eq!(second.name, "sales.sqlite3 (2)");
        assert!(second.added);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A same name inside a group is also regarded as a duplicate.
    #[test]
    fn test_add_file_connection_in_avoids_names_in_groups() {
        let dir = add_file_test_dir("group");
        std::fs::write(
            dir.join("config.yml"),
            "servers:\n  - group_name: g\n    servers:\n      - name: w.duckdb\n        engine: postgres\n        host: h\n",
        )
        .unwrap();
        let db = dir.join("data").join("w.duckdb");
        std::fs::write(&db, b"").unwrap();
        let added = add_file_connection_in(&dir, &db.display().to_string()).unwrap();
        assert_eq!(added.name, "w.duckdb (2)");
        let text = std::fs::read_to_string(dir.join("config.yml")).unwrap();
        let servers = resolved_servers(&text);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[1].1, "duckdb");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Connections inheriting engine / schema from a template, or with a path written in host,
    /// are also treated as the same file and not added twice.
    #[test]
    fn test_add_file_connection_in_detects_resolved_duplicates() {
        let dir = add_file_test_dir("resolved");
        let a = dir.join("data").join("a.db");
        let b = dir.join("data").join("b.sqlite3");
        std::fs::write(&a, b"").unwrap();
        std::fs::write(&b, b"").unwrap();
        // A Windows path contains `\`, so write it as a JSON string (= YAML double quotes)
        let quote = |p: &PathBuf| serde_json::to_string(&p.display().to_string()).unwrap();
        let yaml = format!(
            "server_templates:\n  - name: t\n    engine: sqlite3\n    schema: {}\nservers:\n  - name: via-template\n    template: t\n  - name: via-host\n    engine: sqlite\n    host: {}\n",
            quote(&a),
            quote(&b)
        );
        std::fs::write(dir.join("config.yml"), &yaml).unwrap();

        let found = add_file_connection_in(&dir, &a.display().to_string()).unwrap();
        assert_eq!(
            found,
            FileConnection {
                name: "via-template".into(),
                added: false
            }
        );
        let found = add_file_connection_in(&dir, &b.display().to_string()).unwrap();
        assert_eq!(
            found,
            FileConnection {
                name: "via-host".into(),
                added: false
            }
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("config.yml")).unwrap(),
            yaml
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Choosing the same file via a path containing `..` or via a symlink is not duplicated.
    #[cfg(unix)]
    #[test]
    fn test_add_file_connection_in_compares_canonical_paths() {
        let dir = add_file_test_dir("canonical");
        let db = dir.join("data").join("c.db");
        std::fs::write(&db, b"").unwrap();
        let first = add_file_connection_in(&dir, &db.display().to_string()).unwrap();
        assert!(first.added);

        let dotted = dir.join("data").join("..").join("data").join("c.db");
        let again = add_file_connection_in(&dir, &dotted.display().to_string()).unwrap();
        assert_eq!(
            again,
            FileConnection {
                name: "c.db".into(),
                added: false
            }
        );

        let link = dir.join("link.db");
        std::os::unix::fs::symlink(&db, &link).unwrap();
        let via_link = add_file_connection_in(&dir, &link.display().to_string()).unwrap();
        assert_eq!(
            via_link,
            FileConnection {
                name: "c.db".into(),
                added: false
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Unsupported extensions, nonexistent files and relative paths are not written to the config.
    #[test]
    fn test_add_file_connection_in_rejects_bad_paths() {
        let dir = add_file_test_dir("reject");
        let csv = dir.join("data").join("x.csv");
        std::fs::write(&csv, b"").unwrap();
        for path in [
            csv.display().to_string(),
            dir.join("data").join("missing.db").display().to_string(),
            "relative.db".to_string(),
        ] {
            assert!(add_file_connection_in(&dir, &path).is_err(), "{path}");
        }
        assert!(!dir.join("config.yml").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_config_template_is_valid() {
        // The template must parse as a valid config as-is (zero connections)
        let config = config_from_yaml(CONFIG_TEMPLATE);
        let servers = config.resolve_servers().unwrap();
        assert!(servers.is_empty());
        config.resolve_sqlfiles_dir().unwrap();
    }

    #[test]
    fn test_expand_tilde() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_tilde("~/foo/bar"), home.join("foo/bar"));
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[test]
    #[cfg(unix)]
    fn test_supplement_path() {
        // If absent, it is added
        let path = supplement_path("/usr/bin:/bin");
        assert!(path.split(':').any(|p| p == "/opt/homebrew/bin"));
        assert!(path.split(':').any(|p| p == "/usr/local/bin"));
        // If already present, it is not added again
        let path = supplement_path("/opt/homebrew/bin:/usr/bin");
        let count = path.split(':').filter(|p| *p == "/opt/homebrew/bin").count();
        assert_eq!(count, 1);
    }

    #[test]
    #[cfg(windows)]
    fn test_supplement_path_windows_passthrough() {
        // The Windows PATH is `;`-separated, so pass it through adding nothing.
        // In particular, check that the last element is not broken (it does not become
        // `C:\tools:/opt/homebrew/bin`).
        let base = r"C:\Windows\system32;C:\tools";
        assert_eq!(supplement_path(base), base);
        // Even an empty PATH stays empty (no value like `:/opt/homebrew/bin` is produced).
        assert_eq!(supplement_path(""), "");
    }

    #[test]
    fn test_connection_info_hides_password() {
        let server = ServerConfig {
            name: "s".into(),
            description: None,
            folder_name: None,
            engine: "mysql".into(),
            host: Some("h".into()),
            port: Some(3306),
            schema: Some("db".into()),
            user: Some("u".into()),
            password: Some("secret".into()),
            password_command: None,
            ssh_tunnel: None,
            tls: false,
            ssl_mode: None,
            ssl_root_cert: None,
            aws_profile: None,
            readonly: false,
            allow_dangerous_statements: false,
            group_name: None,
            color: None,
        };
        let info = ConnectionInfo::from(&server);
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("secret"));
    }

    /// Resolves the first entry of servers (templates expanded)
    fn first_server(yaml: &str) -> ServerConfig {
        config_from_yaml(yaml)
            .resolve_servers()
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    }

    #[test]
    fn test_password_command_is_read() {
        // Arrange / Act
        let server = first_server(
            "servers:\n  - name: iam\n    engine: postgres\n    host: h\n    user: u\n    \
             password_command: aws rds generate-db-auth-token --hostname h\n",
        );
        let plain = first_server(
            "servers:\n  - name: p\n    engine: postgres\n    password: secret\n",
        );

        // Assert
        assert_eq!(
            server.password_command().unwrap(),
            Some("aws rds generate-db-auth-token --hostname h")
        );
        assert!(server.password.is_none());
        assert_eq!(plain.password_command().unwrap(), None);
    }

    #[test]
    fn test_password_and_password_command_together_is_error() {
        // Arrange
        let server = first_server(
            "servers:\n  - name: both\n    engine: mysql\n    password: secret\n    \
             password_command: /bin/echo x\n",
        );

        // Act
        let err = server.password_command().unwrap_err().to_string();

        // Assert
        assert!(err.contains("either password or password_command"), "{err}");
        assert!(err.contains("'both'"), "{err}");
    }

    #[test]
    fn test_password_command_is_rejected_for_file_engines() {
        for engine in ["sqlite", "sqlite3", "duckdb"] {
            let server = first_server(&format!(
                "servers:\n  - name: f\n    engine: {engine}\n    schema: /tmp/x.db\n    \
                 password_command: /bin/echo x\n"
            ));
            let err = server.password_command().unwrap_err().to_string();
            assert!(err.contains("cannot be used with"), "{engine}: {err}");
        }
        for engine in ["mysql", "postgres", "mssql", "redis", "elasticsearch", "dynamodb"] {
            let server = first_server(&format!(
                "servers:\n  - name: n\n    engine: {engine}\n    \
                 password_command: /bin/echo x\n"
            ));
            assert!(server.password_command().unwrap().is_some(), "{engine}");
        }
    }

    #[test]
    fn test_blank_password_command_is_error() {
        let server = first_server(
            "servers:\n  - name: b\n    engine: postgres\n    password_command: \"  \"\n",
        );
        assert!(server.password_command().unwrap_err().to_string().contains("is empty"));
    }

    #[test]
    fn test_password_command_is_inherited_from_template() {
        // Arrange
        let inherited = "servers:\n  - name: qa\n    template: iam\n    host: qa-db\n\
                         server_templates:\n  - name: iam\n    engine: postgres\n    \
                         user: iam_ro\n    password_command: /usr/local/bin/token --user iam_ro\n";
        let base = "server_templates:\n  - name: t\n    engine: postgres\n    password: shared\n";
        let both = format!(
            "servers:\n  - name: s\n    template: t\n    password_command: /bin/echo x\n{base}"
        );
        let overridden = format!(
            "servers:\n  - name: s\n    template: t\n    password: null\n    \
             password_command: /bin/echo x\n{base}"
        );

        // Act
        let inherited = first_server(inherited);
        let both = first_server(&both);
        let overridden = first_server(&overridden);

        // Assert
        assert_eq!(
            inherited.password_command().unwrap(),
            Some("/usr/local/bin/token --user iam_ro")
        );
        // A template's password plus the server's password_command counts as both set;
        // `password: null` drops the inherited one
        assert!(both.password_command().is_err());
        assert_eq!(overridden.password_command().unwrap(), Some("/bin/echo x"));
    }

    #[test]
    fn test_connection_info_marks_password_command_without_the_command() {
        // Arrange
        let server = first_server(
            "servers:\n  - name: iam\n    engine: postgres\n    \
             password_command: /opt/secret-fetcher --token-for prod\n",
        );
        let plain = first_server("servers:\n  - name: p\n    engine: postgres\n");

        // Act
        let info = ConnectionInfo::from(&server);
        let json = serde_json::to_string(&info).unwrap();

        // Assert
        assert!(info.password_from_command);
        assert!(!json.contains("secret-fetcher"), "{json}");
        assert!(!ConnectionInfo::from(&plain).password_from_command);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_password_command_trims_only_trailing_newlines() {
        // A value with & = % like an RDS IAM token; leading / trailing spaces are kept
        let password = run_password_command(
            "iam",
            r"/usr/bin/printf ' tok&en=a%%2Fb?X-Amz-Signature=ab== \r\n\n'",
        )
        .await
        .unwrap();
        assert_eq!(password, " tok&en=a%2Fb?X-Amz-Signature=ab== ");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_whitespace_only_password_is_kept() {
        let password = run_password_command("ws", r"/usr/bin/printf ' \t \n'")
            .await
            .unwrap();
        assert_eq!(password, " \t ");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_password_command_empty_output_is_error() {
        for command in ["/usr/bin/true", r"/usr/bin/printf '\n'", r"/usr/bin/printf '\r\n'"] {
            let err = run_password_command("iam", command).await.unwrap_err().to_string();
            assert!(err.contains("produced no output"), "{command}: {err}");
            assert!(err.contains("password_command of server 'iam'"), "{err}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_config_override_command_whitespace_output_is_still_error() {
        let err = run_source_command(r"/usr/bin/printf ' \n'").await.unwrap_err().to_string();
        assert!(err.contains("config_override_command produced no output"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_password_command_failure_shows_stderr_but_not_stdout() {
        // stdout is "hunter2". The command itself may appear in the error, so it is built so
        // that "hunter2" does not occur in the command string
        let err = run_password_command(
            "iam",
            "/bin/sh -c 'printf %s%s hunter 2; echo token expired >&2; exit 3'",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("password_command of server 'iam'"), "{err}");
        assert!(err.contains("code=Some(3)"), "{err}");
        assert!(err.contains("token expired"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_password_command_timeout() {
        let started = std::time::Instant::now();
        let err = run_password_command_with_timeout(
            "iam",
            "/bin/sleep 10",
            Duration::from_millis(200),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("timed out (0.2s)"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_password_command_rejects_non_utf8_output() {
        let err = run_password_command("iam", r"/usr/bin/printf '\377\376'")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-UTF-8"), "{err}");
    }

    fn server_with(
        folder_name: Option<&str>,
        host: Option<&str>,
        engine: &str,
        schema: Option<&str>,
        user: Option<&str>,
    ) -> ServerConfig {
        ServerConfig {
            name: "conn-name".into(),
            description: None,
            folder_name: folder_name.map(|s| s.to_string()),
            engine: engine.into(),
            host: host.map(|s| s.to_string()),
            port: None,
            schema: schema.map(|s| s.to_string()),
            user: user.map(|s| s.to_string()),
            password: None,
            password_command: None,
            ssh_tunnel: None,
            tls: false,
            ssl_mode: None,
            ssl_root_cert: None,
            aws_profile: None,
            readonly: false,
            allow_dangerous_statements: false,
            group_name: None,
            color: None,
        }
    }

    /// The effective TLS mode is "explicit ssl_mode -> verify-full if tls: true -> prefer".
    /// That the default is prefer (may fall back to plaintext) is a deliberate choice for
    /// backward compatibility, so pin it in a test so that a change gets noticed.
    #[test]
    fn test_sql_ssl_mode() {
        let mut s = server_with(None, Some("h"), "postgres", Some("db"), Some("u"));

        // If nothing is specified, prefer, same as the sqlx default
        assert_eq!(s.sql_ssl_mode().unwrap(), SqlSslMode::Prefer);
        assert!(s.sql_ssl_mode().unwrap().allows_plaintext());

        // tls: true is equivalent to verify-full
        s.tls = true;
        assert_eq!(s.sql_ssl_mode().unwrap(), SqlSslMode::VerifyFull);
        assert!(!s.sql_ssl_mode().unwrap().allows_plaintext());

        // ssl_mode takes precedence over tls
        s.ssl_mode = Some("require".into());
        assert_eq!(s.sql_ssl_mode().unwrap(), SqlSslMode::Require);

        // Uppercase, underscores and surrounding whitespace are tolerated
        s.ssl_mode = Some("  VERIFY_CA ".into());
        assert_eq!(s.sql_ssl_mode().unwrap(), SqlSslMode::VerifyCa);

        s.ssl_mode = Some("disable".into());
        assert_eq!(s.sql_ssl_mode().unwrap(), SqlSslMode::Disable);
        assert!(s.sql_ssl_mode().unwrap().allows_plaintext());

        // Unknown values are an error rather than silently falling back to the default
        s.ssl_mode = Some("verify".into());
        assert!(s.sql_ssl_mode().is_err());
        s.ssl_mode = Some("".into());
        assert!(s.sql_ssl_mode().is_err());
    }

    /// ssl_root_cert is only meaningful in modes that verify.
    /// sqlx silently ignores the root CA in non-verifying modes, so a config that specifies
    /// both creates the misconception that "it is verified". Make it an error so that it gets
    /// noticed.
    #[test]
    fn test_sql_ssl_root_cert_requires_verifying_mode() {
        let mut s = server_with(None, Some("h"), "postgres", Some("db"), Some("u"));
        s.ssl_root_cert = Some("~/certs/ca.pem".into());

        // Specifying it together with a non-verifying mode is an error
        assert!(s.sql_ssl_root_cert().is_err()); // default = prefer
        s.ssl_mode = Some("require".into());
        assert!(s.sql_ssl_root_cert().is_err());
        s.ssl_mode = Some("disable".into());
        assert!(s.sql_ssl_root_cert().is_err());

        // It passes in a verifying mode
        s.ssl_mode = Some("verify-ca".into());
        assert_eq!(s.sql_ssl_root_cert().unwrap(), Some("~/certs/ca.pem"));
        s.ssl_mode = None;
        s.tls = true; // = verify-full
        assert_eq!(s.sql_ssl_root_cert().unwrap(), Some("~/certs/ca.pem"));

        // An empty string is an error; unset is None
        s.ssl_root_cert = Some("  ".into());
        assert!(s.sql_ssl_root_cert().is_err());
        s.ssl_root_cert = None;
        assert_eq!(s.sql_ssl_root_cert().unwrap(), None);
    }

    /// The sql_ssl_mode of ConnectionInfo is set for SQL engines and redis
    /// (the frontend shows this value in the connection details tooltip).
    #[test]
    fn test_connection_info_sql_ssl_mode() {
        let s = server_with(None, Some("h"), "postgres", Some("db"), Some("u"));
        assert_eq!(
            ConnectionInfo::from(&s).sql_ssl_mode.as_deref(),
            Some("prefer")
        );

        // Engine name aliases are also picked up
        let mut s = server_with(None, Some("h"), "mariadb", Some("db"), Some("u"));
        s.tls = true;
        assert_eq!(
            ConnectionInfo::from(&s).sql_ssl_mode.as_deref(),
            Some("verify-full")
        );

        // Engines without a TLS mode get null
        let s = server_with(None, None, "sqlite", Some("/tmp/x.sqlite3"), None);
        assert!(ConnectionInfo::from(&s).sql_ssl_mode.is_none());

        // An invalid ssl_mode gives up on display and is null (it errors at connect time)
        let mut s = server_with(None, Some("h"), "postgres", Some("db"), Some("u"));
        s.ssl_mode = Some("bogus".into());
        assert!(ConnectionInfo::from(&s).sql_ssl_mode.is_none());

        // redis reports whether tls is set as-is. Reporting plaintext as disable too lets the user
        // notice that a connection where they thought they had written tls is connecting in
        // plaintext
        // (CYBERNEURA-DEV-420)
        let s = server_with(None, Some("h"), "redis", Some("0"), None);
        assert_eq!(
            ConnectionInfo::from(&s).sql_ssl_mode.as_deref(),
            Some("disable")
        );

        let mut s = server_with(None, Some("h"), "valkey", Some("0"), None);
        s.tls = true;
        assert_eq!(
            ConnectionInfo::from(&s).sql_ssl_mode.as_deref(),
            Some("verify-full")
        );
    }

    #[test]
    fn test_sqlfiles_folder_name() {
        // If folder_name is set, use it (name is not used)
        let s = server_with(Some("my-folder"), Some("h"), "mysql", Some("db"), Some("u"));
        assert_eq!(s.sqlfiles_folder_name(), "my-folder");

        // If folder_name is an empty string, fall back
        let s = server_with(Some("   "), Some("h"), "mysql", Some("db"), Some("u"));
        assert_eq!(s.sqlfiles_folder_name(), "h_mysql_db_u");

        // No folder_name -> <host>_<engine>_<schema>_<user>
        let s = server_with(
            None,
            Some("db.example.com"),
            "postgres",
            Some("prod"),
            Some("app"),
        );
        assert_eq!(s.sqlfiles_folder_name(), "db.example.com_postgres_prod_app");

        // sqlite: no host/user, schema is a file path -> separators are sanitized
        let s = server_with(None, None, "sqlite", Some("/Users/me/data.db"), None);
        assert_eq!(s.sqlfiles_folder_name(), "_sqlite__Users_me_data.db_");

        // Avoid a leading dot (prevents it becoming hidden / a relative path)
        let s = server_with(Some(".hidden"), None, "sqlite", None, None);
        assert_eq!(s.sqlfiles_folder_name(), "_.hidden");
    }

    #[test]
    fn test_sqlfiles_folder_name_dynamodb_discriminator() {
        let mut server = ServerConfig {
            name: "ddb".into(),
            description: None,
            folder_name: None,
            engine: "dynamodb".into(),
            host: None,
            port: None,
            schema: Some("ap-northeast-1".into()),
            user: Some("AKIAEXAMPLEKEYID".into()),
            password: Some("secret".into()),
            password_command: None,
            ssh_tunnel: None,
            readonly: false,
            allow_dangerous_statements: false,
            group_name: None,
            color: None,
            tls: false,
            ssl_mode: None,
            ssl_root_cert: None,
            aws_profile: None,
        };
        // The access key ID is not put in the folder name; it is told apart by a short hash
        let folder = server.sqlfiles_folder_name();
        assert!(!folder.contains("AKIAEXAMPLEKEYID"), "{folder}");
        assert!(folder.contains("key-"), "{folder}");
        // A different key gives a different folder
        let mut other = server.clone();
        other.user = Some("AKIAOTHERKEYID".into());
        assert_ne!(folder, other.sqlfiles_folder_name());
        // If aws_profile is set, use the profile name (non-sensitive)
        server.user = None;
        server.password = None;
        server.aws_profile = Some("myprofile".into());
        let folder = server.sqlfiles_folder_name();
        assert!(folder.contains("myprofile"), "{folder}");
        // When both are present, follow the authentication priority and use the static key side
        // (hash)
        server.user = Some("AKIAEXAMPLEKEYID".into());
        server.password = Some("secret".into());
        let folder = server.sqlfiles_folder_name();
        assert!(folder.contains("key-"), "{folder}");
        assert!(!folder.contains("myprofile"), "{folder}");
        // Stability of the same hash
        assert_eq!(stable_hash_hex("abc"), stable_hash_hex("abc"));
        assert_ne!(stable_hash_hex("abc"), stable_hash_hex("abd"));
    }
}
