#![deny(unsafe_code)]

mod auth;
mod config;
mod launcher;
mod proxy;

use std::collections::BTreeMap;
use std::io::BufRead;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::http::HeaderName;
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::auth::{AuthMode, DEFAULT_SESSION_TTL_SECS, hash_password, random_bytes_32, random_hex};
use crate::config::{
    FileConfig, LoadedConfig, load_config, parse_auth_mode_str, parse_backend_kind_str,
    parse_key_val, resolve_relative_path,
};
use crate::launcher::{
    BackendKind, BackendLaunchConfig, discover_backend, exec_backend, spawn_backend,
};
use crate::proxy::{GatewayConfig, GatewayState, handle_request};

#[derive(Parser)]
#[command(
    name = "agy-server",
    about = "Lightweight gateway and launcher for Antigravity language_server and agy CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the auth/bootstrap reverse proxy in front of an already-running backend.
    Serve(ServeArgs),
    /// Discover/spawn a backend (language_server or agy --hub) and serve the gateway in front of it.
    Run(RunArgs),
    /// Probe the installed backend binary and display its supported flags and env vars.
    Probe(ProbeArgs),
    /// Resolve backend, flags, and env, then replace this process with the backend (for systemd ExecStart).
    ExecBackend(ExecBackendArgs),
    /// Idempotently create 0600 secret files used by systemd units and agy-server.
    EnsureSecrets {
        /// Directory where secret files (csrf_token, hub_auth_secret, session_secret, hub_stdin_secret) are stored.
        #[arg(long)]
        dir: PathBuf,
    },
    /// Initialize a user config directory (~/.config/agy-server) with config.toml and secrets.
    Init(InitArgs),
    /// Show the effective merged configuration with secrets redacted.
    PrintConfig(ConfigArgs),
    /// Generate an Argon2id PHC hash for password_hash / AGY_GATEWAY_PASSWORD_HASH.
    HashPassword {
        /// Plaintext password (if omitted, reads one line from stdin).
        #[arg(long)]
        password: Option<String>,
    },
}

#[derive(Args, Default, Clone)]
struct ConfigArgs {
    /// Explicit path to a TOML config file (e.g. /etc/agy-server/config.toml).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Directory containing config.toml and optional relative secret files.
    #[arg(long)]
    config_dir: Option<PathBuf>,
}

#[derive(Args)]
struct GatewayCommonArgs {
    #[command(flatten)]
    cfg: ConfigArgs,

    /// Address and port for the gateway to listen on (default: 127.0.0.1:8787).
    #[arg(long)]
    listen: Option<SocketAddr>,

    /// Gateway authentication mode (default: password).
    #[arg(long, value_enum)]
    auth_mode: Option<AuthMode>,

    /// Plaintext password for password auth mode (hashed in memory with Argon2id on startup).
    #[arg(long, env = "AGY_GATEWAY_PASSWORD")]
    password: Option<String>,

    /// Pre-hashed Argon2id PHC password hash for password auth mode.
    #[arg(long, env = "AGY_GATEWAY_PASSWORD_HASH")]
    password_hash: Option<String>,

    /// Trusted identity header name for header auth mode (default: Remote-User).
    #[arg(long)]
    auth_header: Option<String>,

    /// Optional hex/string secret used to sign gateway session cookies.
    #[arg(long, env = "AGY_SESSION_SECRET")]
    session_secret: Option<String>,

    /// Optional file containing the secret used to sign gateway session cookies.
    #[arg(long)]
    session_secret_file: Option<PathBuf>,

    /// Mark gateway cookies with the Secure attribute (enable when behind HTTPS).
    #[arg(long)]
    secure_cookie: bool,

    /// Additional allowed Origin(s) for CSRF validation (repeatable, e.g. https://agy.example.com).
    #[arg(long = "public-origin")]
    public_origins: Vec<String>,
}

#[derive(Args)]
struct BackendCommonArgs {
    /// Backend selection: auto (prefers LS > CLI), ls, or cli.
    #[arg(long, value_enum)]
    backend: Option<BackendKind>,

    /// Explicit path to the backend binary (auto-discovered if omitted).
    #[arg(long)]
    ls_bin: Option<PathBuf>,

    /// Loopback HTTP port for the backend (0 chooses an ephemeral port).
    #[arg(long)]
    ls_port: Option<u16>,

    /// Directory passed to backend --gemini_dir (for isolated testing or custom state).
    #[arg(long)]
    gemini_dir: Option<PathBuf>,

    /// App data directory name relative to gemini_dir (default: antigravity).
    #[arg(long)]
    app_data_dir: Option<String>,

    /// Value passed to --override_ide_version (default: 2.43.1).
    #[arg(long)]
    ide_version: Option<String>,

    /// Disable --enable_sidecars even when the backend supports it.
    #[arg(long)]
    no_sidecars: bool,

    /// Pass --allow_all_sidecars when supported by the backend.
    #[arg(long)]
    allow_all_sidecars: bool,

    /// Disable the stdin UI auth secret (X-Codeium-UI-Token) lock.
    #[arg(long)]
    no_hub_secret: bool,

    /// Pass --headless to the backend (prints OAuth URLs instead of opening a browser).
    #[arg(long)]
    headless: bool,

    /// Pass --persistent_mode when supported by the backend.
    #[arg(long)]
    persistent_mode: bool,

    /// Extra CLI flag passed straight through to the backend (repeatable).
    #[arg(long = "backend-arg", allow_hyphen_values = true)]
    backend_args: Vec<String>,

    /// Extra environment variable KEY=VALUE passed straight through to the backend (repeatable).
    #[arg(long = "backend-env")]
    backend_env: Vec<String>,

    /// Additional passthrough flags placed after `--`.
    #[arg(last = true)]
    trailing_args: Vec<String>,
}

#[derive(Args)]
struct ServeArgs {
    #[command(flatten)]
    gw: GatewayCommonArgs,

    /// Loopback address and port of the running backend HTTP endpoint.
    #[arg(long)]
    upstream: Option<SocketAddr>,

    /// Admin CSRF token for calling POST /auth/mint on the upstream backend.
    #[arg(long, env = "ANTIGRAVITY_SERVER_CSRF_TOKEN")]
    csrf_token: Option<String>,

    /// File containing the admin CSRF token.
    #[arg(long)]
    csrf_token_file: Option<PathBuf>,

    /// Optional per-launch Hub auth secret injected as X-Codeium-UI-Token.
    #[arg(long, env = "AGY_HUB_AUTH_SECRET")]
    hub_auth_secret: Option<String>,

    /// Optional file containing the per-launch Hub auth secret.
    #[arg(long)]
    hub_auth_secret_file: Option<PathBuf>,
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    gw: GatewayCommonArgs,

    #[command(flatten)]
    backend: BackendCommonArgs,
}

#[derive(Args)]
struct ProbeArgs {
    #[command(flatten)]
    cfg: ConfigArgs,

    /// Backend selection: auto, ls, or cli.
    #[arg(long, value_enum)]
    backend: Option<BackendKind>,

    /// Explicit path to the backend binary (auto-discovered if omitted).
    #[arg(long)]
    ls_bin: Option<PathBuf>,

    /// Output capabilities as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct ExecBackendArgs {
    #[command(flatten)]
    cfg: ConfigArgs,

    #[command(flatten)]
    backend: BackendCommonArgs,

    /// Admin CSRF token injected into the backend (env or fallback argv).
    #[arg(long, env = "ANTIGRAVITY_SERVER_CSRF_TOKEN")]
    csrf_token: Option<String>,

    /// File containing the admin CSRF token.
    #[arg(long)]
    csrf_token_file: Option<PathBuf>,

    /// Additional allowed Origin(s) for --allowed_ingress_origins.
    #[arg(long = "public-origin")]
    public_origins: Vec<String>,
}

struct ResolvedGatewaySettings {
    listen: SocketAddr,
    auth_mode: AuthMode,
    password_hash: Option<String>,
    generated_password: Option<String>,
    auth_header: HeaderName,
    session_secret: [u8; 32],
    session_ttl_secs: u64,
    secure_cookie: bool,
    public_origins: Vec<String>,
}

async fn read_secret(
    value: Option<String>,
    file: Option<PathBuf>,
    base_dir: Option<&Path>,
) -> Result<Option<String>> {
    if let Some(v) = value {
        let trimmed = v.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed));
        }
    }
    if let Some(raw_path) = file {
        let path = resolve_relative_path(base_dir, raw_path);
        let contents = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("failed to read secret file {}", path.display()))?;
        let trimmed = contents.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed));
        }
    }
    Ok(None)
}

async fn resolve_gateway_settings(
    args: &GatewayCommonArgs,
    loaded: &LoadedConfig,
    allow_generate_password: bool,
) -> Result<ResolvedGatewaySettings> {
    let f = &loaded.config.gateway;
    let base_dir = loaded.base_dir.as_deref();

    let listen = args
        .listen
        .or(f.listen)
        .unwrap_or_else(|| "127.0.0.1:8787".parse().expect("valid default socket addr"));

    let auth_mode = match args.auth_mode {
        Some(m) => m,
        None => match f.auth_mode.as_deref() {
            Some(s) => parse_auth_mode_str(s)?,
            None => AuthMode::Password,
        },
    };

    let auth_header_str = args
        .auth_header
        .as_deref()
        .or(f.auth_header.as_deref())
        .unwrap_or("Remote-User");
    let auth_header =
        HeaderName::from_bytes(auth_header_str.as_bytes()).context("invalid auth_header name")?;

    let (password_hash, generated_password) = if auth_mode != AuthMode::Password {
        (None, None)
    } else if let Some(hash) = args
        .password_hash
        .as_deref()
        .or(f.password_hash.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (Some(hash.to_string()), None)
    } else if let Some(plain) = args
        .password
        .as_deref()
        .or(f.password.as_deref())
        .filter(|s| !s.is_empty())
    {
        (Some(hash_password(plain)?), None)
    } else if allow_generate_password {
        let generated = random_hex(8);
        (Some(hash_password(&generated)?), Some(generated))
    } else {
        anyhow::bail!(
            "password auth mode requires password / password_hash (via CLI, env, or config.toml)"
        );
    };

    let session_secret = if let Some(raw) = read_secret(
        args.session_secret
            .clone()
            .or_else(|| f.session_secret.clone()),
        args.session_secret_file
            .clone()
            .or_else(|| f.session_secret_file.clone()),
        base_dir,
    )
    .await?
    {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(raw.as_bytes());
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    } else {
        random_bytes_32()
    };

    let session_ttl_secs = f.session_ttl_secs.unwrap_or(DEFAULT_SESSION_TTL_SECS);
    let secure_cookie = args.secure_cookie || f.secure_cookie.unwrap_or(false);
    let mut public_origins = f.public_origins.clone();
    public_origins.extend(args.public_origins.iter().cloned());

    Ok(ResolvedGatewaySettings {
        listen,
        auth_mode,
        password_hash,
        generated_password,
        auth_header,
        session_secret,
        session_ttl_secs,
        secure_cookie,
        public_origins,
    })
}

fn resolve_backend_config(
    args: &BackendCommonArgs,
    loaded: &LoadedConfig,
    csrf_token: String,
    hub_auth_secret: Option<String>,
    allowed_origins: Vec<String>,
) -> Result<BackendLaunchConfig> {
    let f = &loaded.config.backend;
    let base_dir = loaded.base_dir.as_deref();

    let kind = match args.backend {
        Some(k) => k,
        None => match f.kind.as_deref() {
            Some(s) => parse_backend_kind_str(s)?,
            None => BackendKind::Auto,
        },
    };
    let explicit_bin = args
        .ls_bin
        .clone()
        .or_else(|| f.binary.clone().map(|p| resolve_relative_path(base_dir, p)));
    let backend = discover_backend(kind, explicit_bin)?;

    let http_port = args.ls_port.or(f.http_port).unwrap_or(0);
    let gemini_dir = args
        .gemini_dir
        .clone()
        .or_else(|| f.gemini_dir.clone())
        .map(|p| resolve_relative_path(base_dir, p));
    let app_data_dir = args
        .app_data_dir
        .clone()
        .or_else(|| f.app_data_dir.clone())
        .unwrap_or_else(|| "antigravity".to_string());
    let ide_version = args
        .ide_version
        .clone()
        .or_else(|| f.ide_version.clone())
        .unwrap_or_else(|| "2.43.1".to_string());

    let enable_sidecars = if args.no_sidecars {
        false
    } else {
        f.enable_sidecars.unwrap_or(true)
    };
    let allow_all_sidecars = args.allow_all_sidecars || f.allow_all_sidecars.unwrap_or(false);
    let persistent_mode = args.persistent_mode || f.persistent_mode.unwrap_or(false);
    let headless = args.headless || f.headless.unwrap_or(false);

    let mut extra_args = f.extra_args.clone();
    extra_args.extend(args.backend_args.iter().cloned());
    extra_args.extend(args.trailing_args.iter().cloned());

    let mut extra_env: BTreeMap<String, String> = f.env.clone();
    for item in &args.backend_env {
        let (k, v) = parse_key_val(item)?;
        extra_env.insert(k, v);
    }

    Ok(BackendLaunchConfig {
        backend,
        http_port,
        csrf_token,
        hub_auth_secret,
        gemini_dir,
        app_data_dir,
        ide_version,
        allowed_origins,
        enable_sidecars,
        allow_all_sidecars,
        headless,
        persistent_mode,
        extra_args,
        extra_env,
    })
}

fn redact_config(cfg: &FileConfig) -> FileConfig {
    let mut out = FileConfig {
        gateway: serde_json::from_value(serde_json::to_value(&cfg.gateway).unwrap()).unwrap(),
        upstream: serde_json::from_value(serde_json::to_value(&cfg.upstream).unwrap()).unwrap(),
        backend: serde_json::from_value(serde_json::to_value(&cfg.backend).unwrap()).unwrap(),
    };
    if out.gateway.password.is_some() {
        out.gateway.password = Some("[REDACTED]".to_string());
    }
    if out.gateway.password_hash.is_some() {
        out.gateway.password_hash = Some("[REDACTED]".to_string());
    }
    if out.gateway.session_secret.is_some() {
        out.gateway.session_secret = Some("[REDACTED]".to_string());
    }
    if out.upstream.csrf_token.is_some() {
        out.upstream.csrf_token = Some("[REDACTED]".to_string());
    }
    if out.upstream.hub_auth_secret.is_some() {
        out.upstream.hub_auth_secret = Some("[REDACTED]".to_string());
    }
    out
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn serve_gateway(state: Arc<GatewayState>, listen: SocketAddr) -> Result<()> {
    let app = Router::new().fallback(handle_request).with_state(state);
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("failed to bind gateway listener on {listen}"))?;
    info!("agy-server listening on http://{listen}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("gateway HTTP server failed")?;
    Ok(())
}

#[derive(Args)]
struct InitArgs {
    /// Target config directory (default: $XDG_CONFIG_HOME/agy-server or ~/.config/agy-server).
    #[arg(long)]
    config_dir: Option<PathBuf>,

    /// Address and port for the gateway to listen on.
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,

    /// Fixed loopback port shared by the backend and gateway.
    #[arg(long, default_value_t = 4400)]
    upstream_port: u16,

    /// Gateway password (a random password is generated and printed if omitted).
    #[arg(long)]
    password: Option<String>,

    /// Backend selection: auto, ls, or cli.
    #[arg(long, value_enum, default_value_t = BackendKind::Auto)]
    backend: BackendKind,

    /// Enable --allow_all_sidecars in the generated config.toml.
    #[arg(long)]
    allow_all_sidecars: bool,

    /// Overwrite an existing config.toml.
    #[arg(long)]
    force: bool,
}

fn default_user_config_dir() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(xdg).join("agy-server"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".config").join("agy-server"));
    }
    anyhow::bail!("could not determine user config directory; pass --config-dir explicitly");
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("failed to set permissions on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn write_secret_file(path: &Path, contents: &str) -> Result<()> {
    std::fs::write(path, contents)
        .with_context(|| format!("failed to write secret file {}", path.display()))?;
    set_mode(path, 0o600)?;
    Ok(())
}

fn ensure_secret_hex_file(path: &Path) -> Result<String> {
    if path.is_file() {
        let existing = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read existing secret file {}", path.display()))?;
        let trimmed = existing.trim().to_string();
        if !trimmed.is_empty() {
            set_mode(path, 0o600)?;
            return Ok(trimmed);
        }
    }
    let generated = random_hex(32);
    write_secret_file(path, &format!("{generated}\n"))?;
    Ok(generated)
}

fn ensure_secrets_in_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create secrets directory {}", dir.display()))?;
    set_mode(dir, 0o700)?;

    let _csrf = ensure_secret_hex_file(&dir.join("csrf_token"))?;
    let hub_secret = ensure_secret_hex_file(&dir.join("hub_auth_secret"))?;
    let _session = ensure_secret_hex_file(&dir.join("session_secret"))?;

    let stdin_path = dir.join("hub_stdin_secret");
    if !stdin_path.is_file() {
        // Line 1 is empty host_bridge_token; line 2 is the X-Codeium-UI-Token secret.
        write_secret_file(&stdin_path, &format!("\n{hub_secret}\n"))?;
    } else {
        set_mode(&stdin_path, 0o600)?;
    }
    Ok(())
}

fn init_config_dir(args: &InitArgs) -> Result<(PathBuf, Option<String>)> {
    let config_dir = match args.config_dir {
        Some(ref d) => d.clone(),
        None => default_user_config_dir()?,
    };
    std::fs::create_dir_all(&config_dir)
        .with_context(|| format!("failed to create config directory {}", config_dir.display()))?;
    set_mode(&config_dir, 0o700)?;

    let secrets_dir = config_dir.join("secrets");
    ensure_secrets_in_dir(&secrets_dir)?;

    let config_path = config_dir.join("config.toml");
    if config_path.exists() && !args.force {
        anyhow::bail!(
            "{} already exists (pass --force to overwrite)",
            config_path.display()
        );
    }

    let (plain_pwd, generated_pwd) = match args.password.as_deref() {
        Some(p) if !p.is_empty() => (p.to_string(), None),
        _ => {
            let g = random_hex(8);
            (g.clone(), Some(g))
        }
    };
    let password_hash = hash_password(&plain_pwd)?;
    let kind_str = match args.backend {
        BackendKind::Auto => "auto",
        BackendKind::Ls => "ls",
        BackendKind::Cli => "cli",
    };

    let toml_content = format!(
        r#"# Generated by `agy-server init`

[gateway]
listen = "{listen}"
auth_mode = "password"
password_hash = "{password_hash}"
session_secret_file = "secrets/session_secret"
session_ttl_secs = {ttl}
secure_cookie = false
public_origins = []

[upstream]
addr = "127.0.0.1:{upstream_port}"
csrf_token_file = "secrets/csrf_token"
hub_auth_secret_file = "secrets/hub_auth_secret"

[backend]
kind = "{kind_str}"
http_port = {upstream_port}
app_data_dir = "antigravity"
ide_version = "2.43.1"
enable_sidecars = true
allow_all_sidecars = {allow_all}
persistent_mode = true
headless = false
use_hub_secret = true
extra_args = []

[backend.env]
"#,
        listen = args.listen,
        ttl = DEFAULT_SESSION_TTL_SECS,
        upstream_port = args.upstream_port,
        allow_all = args.allow_all_sidecars,
    );
    write_secret_file(&config_path, &toml_content)?;
    Ok((config_path, generated_pwd))
}

#[derive(Serialize)]
struct PrintConfigView {
    config_path: Option<PathBuf>,
    config: FileConfig,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::HashPassword { password } => {
            let plain = match password {
                Some(p) => p,
                None => {
                    let mut line = String::new();
                    std::io::stdin()
                        .lock()
                        .read_line(&mut line)
                        .context("failed to read password from stdin")?;
                    line.trim_end_matches(['\r', '\n']).to_string()
                }
            };
            if plain.is_empty() {
                anyhow::bail!("password cannot be empty");
            }
            println!("{}", hash_password(&plain)?);
            Ok(())
        }
        Commands::PrintConfig(cfg_args) => {
            let loaded = load_config(cfg_args.config.as_deref(), cfg_args.config_dir.as_deref())?;
            let view = PrintConfigView {
                config_path: loaded.path,
                config: redact_config(&loaded.config),
            };
            println!("{}", serde_json::to_string_pretty(&view)?);
            Ok(())
        }
        Commands::Probe(args) => {
            let loaded = load_config(args.cfg.config.as_deref(), args.cfg.config_dir.as_deref())?;
            let kind = match args.backend {
                Some(k) => k,
                None => match loaded.config.backend.kind.as_deref() {
                    Some(s) => parse_backend_kind_str(s)?,
                    None => BackendKind::Auto,
                },
            };
            let explicit = args.ls_bin.or_else(|| {
                loaded
                    .config
                    .backend
                    .binary
                    .clone()
                    .map(|p| resolve_relative_path(loaded.base_dir.as_deref(), p))
            });
            let discovered = discover_backend(kind, explicit)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&discovered)?);
            } else {
                println!("Backend kind : {}", discovered.kind.as_str());
                println!("Exec path    : {}", discovered.exec_path.display());
                println!("Probe path   : {}", discovered.probe_path.display());
                let c = &discovered.capabilities;
                println!("Capabilities :");
                println!("  standalone                            : {}", c.standalone);
                println!("  hub_flag                              : {}", c.hub_flag);
                println!(
                    "  hub_port_flag                         : {}",
                    c.hub_port_flag
                );
                println!(
                    "  enable_sidecars                       : {}",
                    c.enable_sidecars
                );
                println!(
                    "  allow_all_sidecars                    : {}",
                    c.allow_all_sidecars
                );
                println!(
                    "  allowed_ingress_origins               : {}",
                    c.allowed_ingress_origins
                );
                println!(
                    "  require_authenticated_ui_bootstrap    : {} (env: {})",
                    c.require_authenticated_ui_bootstrap_flag,
                    c.env_require_authenticated_ui_bootstrap
                );
                println!(
                    "  ANTIGRAVITY_SERVER_CSRF_TOKEN         : {}",
                    c.env_csrf_token
                );
                println!(
                    "  read_host_bridge_token_from_stdin     : {}",
                    c.read_host_bridge_token_from_stdin
                );
                println!(
                    "  persistent_mode                       : {}",
                    c.persistent_mode
                );
                println!(
                    "  embedded_web_bundle                   : {}",
                    c.embedded_web_bundle
                );
            }
            Ok(())
        }
        Commands::EnsureSecrets { dir } => {
            ensure_secrets_in_dir(&dir)?;
            Ok(())
        }
        Commands::Init(args) => {
            let (config_path, generated_pwd) = init_config_dir(&args)?;
            println!("Initialized config: {}", config_path.display());
            if let Some(pwd) = generated_pwd {
                println!("Generated gateway password: {pwd}");
            }
            println!("\nNext steps (Linux systemd --user):");
            println!("  systemctl --user enable --now agy-server.service");
            println!("  loginctl enable-linger \"$USER\"");
            Ok(())
        }
        Commands::ExecBackend(args) => {
            let loaded = load_config(args.cfg.config.as_deref(), args.cfg.config_dir.as_deref())?;
            let csrf_token = read_secret(
                args.csrf_token
                    .or_else(|| loaded.config.upstream.csrf_token.clone()),
                args.csrf_token_file
                    .or_else(|| loaded.config.upstream.csrf_token_file.clone()),
                loaded.base_dir.as_deref(),
            )
            .await?
            .unwrap_or_default();

            let use_hub_secret =
                !args.backend.no_hub_secret && loaded.config.backend.use_hub_secret.unwrap_or(true);
            // Sentinel non-empty string instructs build_backend_command_spec to pass
            // --read_host_bridge_token_from_stdin; systemd supplies the actual secret via StandardInput.
            let hub_secret_marker = if use_hub_secret {
                Some("systemd-stdin".to_string())
            } else {
                None
            };
            let mut origins = loaded.config.gateway.public_origins.clone();
            origins.extend(args.public_origins);

            let mut cfg = resolve_backend_config(
                &args.backend,
                &loaded,
                csrf_token,
                hub_secret_marker,
                origins,
            )?;
            if cfg.http_port == 0 {
                cfg.http_port = loaded
                    .config
                    .upstream
                    .addr
                    .map(|a| a.port())
                    .unwrap_or(4400);
            }
            exec_backend(&cfg)
        }
        Commands::Serve(args) => {
            let loaded = load_config(
                args.gw.cfg.config.as_deref(),
                args.gw.cfg.config_dir.as_deref(),
            )?;
            let gw = resolve_gateway_settings(&args.gw, &loaded, false).await?;
            let upstream = args
                .upstream
                .or(loaded.config.upstream.addr)
                .unwrap_or_else(|| {
                    let port = loaded
                        .config
                        .backend
                        .http_port
                        .filter(|&p| p != 0)
                        .unwrap_or(4400);
                    SocketAddr::from(([127, 0, 0, 1], port))
                });
            let csrf_token = read_secret(
                args.csrf_token
                    .or_else(|| loaded.config.upstream.csrf_token.clone()),
                args.csrf_token_file
                    .or_else(|| loaded.config.upstream.csrf_token_file.clone()),
                loaded.base_dir.as_deref(),
            )
            .await?
            .context(
                "missing CSRF token (provide --csrf-token, --csrf-token-file, ANTIGRAVITY_SERVER_CSRF_TOKEN, or [upstream])",
            )?;
            let hub_auth_secret = read_secret(
                args.hub_auth_secret
                    .or_else(|| loaded.config.upstream.hub_auth_secret.clone()),
                args.hub_auth_secret_file
                    .or_else(|| loaded.config.upstream.hub_auth_secret_file.clone()),
                loaded.base_dir.as_deref(),
            )
            .await?;

            let state = Arc::new(GatewayState::new(GatewayConfig {
                upstream_addr: upstream,
                csrf_token,
                hub_auth_secret,
                auth_mode: gw.auth_mode,
                password_hash: gw.password_hash,
                auth_header: gw.auth_header,
                session_secret: gw.session_secret,
                session_ttl_secs: gw.session_ttl_secs,
                secure_cookie: gw.secure_cookie,
                extra_origins: gw.public_origins,
            }));
            serve_gateway(state, gw.listen).await
        }
        Commands::Run(args) => {
            let loaded = load_config(
                args.gw.cfg.config.as_deref(),
                args.gw.cfg.config_dir.as_deref(),
            )?;
            let gw = resolve_gateway_settings(&args.gw, &loaded, true).await?;

            let csrf_token = read_secret(
                loaded.config.upstream.csrf_token.clone(),
                loaded.config.upstream.csrf_token_file.clone(),
                loaded.base_dir.as_deref(),
            )
            .await?
            .unwrap_or_else(|| random_hex(32));

            let use_hub_secret =
                !args.backend.no_hub_secret && loaded.config.backend.use_hub_secret.unwrap_or(true);
            let hub_auth_secret = if use_hub_secret {
                Some(
                    read_secret(
                        loaded.config.upstream.hub_auth_secret.clone(),
                        loaded.config.upstream.hub_auth_secret_file.clone(),
                        loaded.base_dir.as_deref(),
                    )
                    .await?
                    .unwrap_or_else(|| random_hex(32)),
                )
            } else {
                None
            };

            let backend_cfg = resolve_backend_config(
                &args.backend,
                &loaded,
                csrf_token.clone(),
                hub_auth_secret.clone(),
                gw.public_origins.clone(),
            )?;

            let mut running = spawn_backend(&backend_cfg).await?;
            let upstream = SocketAddr::from(([127, 0, 0, 1], running.port));

            if let Some(ref pwd) = gw.generated_password {
                println!("Generated gateway password: {pwd}");
            }
            println!(
                "Open http://{} (proxying {} backend at http://{upstream})",
                gw.listen,
                backend_cfg.backend.kind.as_str()
            );

            let state = Arc::new(GatewayState::new(GatewayConfig {
                upstream_addr: upstream,
                csrf_token,
                hub_auth_secret,
                auth_mode: gw.auth_mode,
                password_hash: gw.password_hash,
                auth_header: gw.auth_header,
                session_secret: gw.session_secret,
                session_ttl_secs: gw.session_ttl_secs,
                secure_cookie: gw.secure_cookie,
                extra_origins: gw.public_origins,
            }));

            let res = serve_gateway(state, gw.listen).await;
            running.shutdown().await;
            res
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ensure_secrets_idempotent_and_permissions() {
        let dir = std::env::temp_dir().join(format!("agy-secrets-test-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);

        ensure_secrets_in_dir(&dir).expect("first ensure should succeed");
        let csrf1 = std::fs::read_to_string(dir.join("csrf_token")).unwrap();
        let hub1 = std::fs::read_to_string(dir.join("hub_auth_secret")).unwrap();
        let sess1 = std::fs::read_to_string(dir.join("session_secret")).unwrap();
        let stdin1 = std::fs::read_to_string(dir.join("hub_stdin_secret")).unwrap();
        assert_eq!(stdin1, format!("\n{}\n", hub1.trim()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(dir.join("csrf_token"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // Remove only hub_stdin_secret and verify regeneration reuses existing hub_auth_secret.
        std::fs::remove_file(dir.join("hub_stdin_secret")).unwrap();
        ensure_secrets_in_dir(&dir).expect("second ensure should succeed");
        assert_eq!(
            std::fs::read_to_string(dir.join("csrf_token")).unwrap(),
            csrf1
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("hub_auth_secret")).unwrap(),
            hub1
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("session_secret")).unwrap(),
            sess1
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("hub_stdin_secret")).unwrap(),
            format!("\n{}\n", hub1.trim())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_init_creates_valid_toml_and_secrets() {
        let dir = std::env::temp_dir().join(format!("agy-init-test-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);

        let args = InitArgs {
            config_dir: Some(dir.clone()),
            listen: "127.0.0.1:9999".parse().unwrap(),
            upstream_port: 4455,
            password: Some("unit-test-pass".to_string()),
            backend: BackendKind::Ls,
            allow_all_sidecars: true,
            force: false,
        };
        let (cfg_path, gen_pwd) = init_config_dir(&args).expect("init should succeed");
        assert!(gen_pwd.is_none());
        let loaded = load_config(Some(&cfg_path), None).expect("generated config must parse");
        assert_eq!(loaded.config.gateway.listen.unwrap().port(), 9999);
        assert_eq!(loaded.config.upstream.addr.unwrap().port(), 4455);
        assert_eq!(loaded.config.backend.http_port, Some(4455));
        assert_eq!(loaded.config.backend.kind.as_deref(), Some("ls"));
        assert_eq!(loaded.config.backend.allow_all_sidecars, Some(true));
        assert!(dir.join("secrets").join("hub_stdin_secret").is_file());

        // Without --force, second init should fail cleanly.
        assert!(init_config_dir(&args).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
