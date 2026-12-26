use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::auth::AuthMode;
use crate::launcher::BackendKind;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct FileConfig {
    pub gateway: GatewayFileConfig,
    pub upstream: UpstreamFileConfig,
    pub backend: BackendFileConfig,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct GatewayFileConfig {
    pub listen: Option<SocketAddr>,
    pub auth_mode: Option<String>,
    pub password: Option<String>,
    pub password_hash: Option<String>,
    pub auth_header: Option<String>,
    pub session_secret: Option<String>,
    pub session_secret_file: Option<PathBuf>,
    pub session_ttl_secs: Option<u64>,
    pub secure_cookie: Option<bool>,
    pub public_origins: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct UpstreamFileConfig {
    pub addr: Option<SocketAddr>,
    pub csrf_token: Option<String>,
    pub csrf_token_file: Option<PathBuf>,
    pub hub_auth_secret: Option<String>,
    pub hub_auth_secret_file: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct BackendFileConfig {
    pub kind: Option<String>,
    pub binary: Option<PathBuf>,
    pub http_port: Option<u16>,
    pub gemini_dir: Option<PathBuf>,
    pub app_data_dir: Option<String>,
    pub ide_version: Option<String>,
    pub enable_sidecars: Option<bool>,
    pub allow_all_sidecars: Option<bool>,
    pub persistent_mode: Option<bool>,
    pub headless: Option<bool>,
    pub use_hub_secret: Option<bool>,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug)]
pub struct LoadedConfig {
    pub path: Option<PathBuf>,
    pub base_dir: Option<PathBuf>,
    pub config: FileConfig,
}

fn read_and_parse(path: &Path) -> Result<LoadedConfig> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let config: FileConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML config file {}", path.display()))?;
    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    Ok(LoadedConfig {
        path: Some(path.to_path_buf()),
        base_dir,
        config,
    })
}

fn default_config_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(xdg).join("agy-server").join("config.toml"));
    } else if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("agy-server")
                .join("config.toml"),
        );
    }
    candidates.push(PathBuf::from("/etc/agy-server/config.toml"));
    candidates
}

pub fn load_config(config_file: Option<&Path>, config_dir: Option<&Path>) -> Result<LoadedConfig> {
    if let Some(path) = config_file {
        return read_and_parse(path);
    }
    if let Some(dir) = config_dir {
        let path = dir.join("config.toml");
        if !path.is_file() {
            anyhow::bail!(
                "config.toml not found inside specified --config-dir: {}",
                dir.display()
            );
        }
        return read_and_parse(&path);
    }
    for candidate in default_config_candidates() {
        if candidate.is_file() {
            return read_and_parse(&candidate);
        }
    }
    Ok(LoadedConfig {
        path: None,
        base_dir: None,
        config: FileConfig::default(),
    })
}

pub fn resolve_relative_path(base_dir: Option<&Path>, path: PathBuf) -> PathBuf {
    if path.is_relative()
        && let Some(dir) = base_dir
    {
        return dir.join(path);
    }
    path
}

pub fn parse_auth_mode_str(raw: &str) -> Result<AuthMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "password" => Ok(AuthMode::Password),
        "header" => Ok(AuthMode::Header),
        "none" => Ok(AuthMode::None),
        other => anyhow::bail!("invalid auth_mode {other:?} (expected password, header, or none)"),
    }
}

pub fn parse_backend_kind_str(raw: &str) -> Result<BackendKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(BackendKind::Auto),
        "ls" | "language_server" | "language-server" => Ok(BackendKind::Ls),
        "cli" | "agy" => Ok(BackendKind::Cli),
        other => anyhow::bail!("invalid backend.kind {other:?} (expected auto, ls, or cli)"),
    }
}

pub fn parse_key_val(raw: &str) -> Result<(String, String)> {
    let (key, value) = raw
        .split_once('=')
        .ok_or_else(|| anyhow::anyhow!("expected KEY=VALUE, got {raw:?}"))?;
    let trimmed_key = key.trim();
    if trimmed_key.is_empty() {
        anyhow::bail!("environment variable key cannot be empty in {raw:?}");
    }
    Ok((trimmed_key.to_string(), value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_full_toml_and_relative_paths() {
        let toml_src = r#"
[gateway]
listen = "0.0.0.0:9090"
auth_mode = "password"
password_hash = "$argon2id$test"
session_secret_file = "secrets/session"
public_origins = ["https://agy.example.com"]

[upstream]
addr = "127.0.0.1:42000"
csrf_token_file = "csrf.tok"

[backend]
kind = "cli"
enable_sidecars = true
allow_all_sidecars = true
extra_args = ["--locale", "zh-CN"]

[backend.env]
FOO = "bar"
"#;
        let parsed: FileConfig = toml::from_str(toml_src).expect("toml should parse");
        assert_eq!(parsed.gateway.listen.unwrap().port(), 9090);
        assert_eq!(parsed.backend.kind.as_deref(), Some("cli"));
        assert_eq!(parsed.backend.allow_all_sidecars, Some(true));
        assert_eq!(parsed.backend.extra_args, vec!["--locale", "zh-CN"]);
        assert_eq!(
            parsed.backend.env.get("FOO").map(String::as_str),
            Some("bar")
        );

        let base = Path::new("/etc/agy-server");
        assert_eq!(
            resolve_relative_path(Some(base), parsed.upstream.csrf_token_file.unwrap()),
            PathBuf::from("/etc/agy-server/csrf.tok")
        );
        assert_eq!(
            resolve_relative_path(Some(base), PathBuf::from("/abs/secret")),
            PathBuf::from("/abs/secret")
        );
    }

    #[test]
    fn test_missing_explicit_config_errors() {
        let err = load_config(
            Some(Path::new("/tmp/definitely-missing-agy-cfg.toml")),
            None,
        )
        .expect_err("missing explicit config file must fail");
        assert!(err.to_string().contains("failed to read config file"));

        let err_dir = load_config(None, Some(Path::new("/tmp/definitely-missing-agy-dir")))
            .expect_err("missing explicit config dir must fail");
        assert!(err_dir.to_string().contains("config.toml not found"));
    }

    #[test]
    fn test_parse_key_val() {
        assert_eq!(
            parse_key_val("FOO=bar=baz").unwrap(),
            ("FOO".to_string(), "bar=baz".to_string())
        );
        assert!(parse_key_val("NO_EQUALS").is_err());
        assert!(parse_key_val("=value").is_err());
    }
}
