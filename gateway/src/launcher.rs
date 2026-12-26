use std::collections::BTreeMap;
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tracing::{info, warn};

const LS_API_SERVER_URL: &str = "https://generativelanguage.googleapis.com";
const LS_CLOUD_CODE_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
const LS_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const PROBE_CHUNK_SIZE: usize = 1024 * 1024;
const PROBE_OVERLAP: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
pub enum BackendKind {
    Auto,
    Ls,
    Cli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ResolvedBackendKind {
    Ls,
    Cli,
}

impl ResolvedBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ls => "ls",
            Self::Cli => "cli",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BackendCapabilities {
    pub standalone: bool,
    pub hub_flag: bool,
    pub hub_port_flag: bool,
    pub enable_sidecars: bool,
    pub allow_all_sidecars: bool,
    pub allowed_ingress_origins: bool,
    pub require_authenticated_ui_bootstrap_flag: bool,
    pub env_require_authenticated_ui_bootstrap: bool,
    pub env_csrf_token: bool,
    pub read_host_bridge_token_from_stdin: bool,
    pub persistent_mode: bool,
    pub embedded_web_bundle: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredBackend {
    pub kind: ResolvedBackendKind,
    pub exec_path: PathBuf,
    pub probe_path: PathBuf,
    pub capabilities: BackendCapabilities,
}

#[derive(Debug, Clone)]
pub struct BackendLaunchConfig {
    pub backend: DiscoveredBackend,
    pub http_port: u16,
    pub csrf_token: String,
    pub hub_auth_secret: Option<String>,
    pub gemini_dir: Option<PathBuf>,
    pub app_data_dir: String,
    pub ide_version: String,
    pub allowed_origins: Vec<String>,
    pub enable_sidecars: bool,
    pub allow_all_sidecars: bool,
    pub headless: bool,
    pub persistent_mode: bool,
    pub extra_args: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct BackendCommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub expected_port: Option<u16>,
}

pub struct RunningBackend {
    pub port: u16,
    child: Child,
}

impl RunningBackend {
    pub async fn shutdown(&mut self) {
        let Some(pid) = self.child.id() else {
            return;
        };
        info!("shutting down backend (pid={pid})");
        #[cfg(unix)]
        {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .await;
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.start_kill();
        }

        match tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await {
            Ok(Ok(status)) => info!("backend exited: {status}"),
            Ok(Err(err)) => warn!("failed waiting for backend exit: {err}"),
            Err(_) => {
                warn!("backend did not exit within 5s, killing forcefully");
                let _ = self.child.kill().await;
            }
        }
    }
}

/// Streams a binary file in overlapping 1 MiB chunks to probe supported flags and env vars
/// without loading the entire 200-300 MB executable into memory.
pub fn probe_binary_capabilities(path: &Path) -> Result<BackendCapabilities> {
    use memchr::memmem::Finder;

    let mut file = std::fs::File::open(path).with_context(|| {
        format!(
            "failed to open backend binary for probing: {}",
            path.display()
        )
    })?;
    let mut caps = BackendCapabilities::default();
    let f_standalone = Finder::new(b"Whether to run in standalone mode");
    let f_hub_flag = Finder::new(b"Serve the Web UI on a local port instead of the terminal UI");
    let f_hub_port = Finder::new(b"hub-port");
    let f_enable_sidecars = Finder::new(b"enable_sidecars");
    let f_allow_all_sidecars = Finder::new(b"allow_all_sidecars");
    let f_allowed_ingress_origins = Finder::new(b"allowed_ingress_origins");
    let f_req_ui_boot_flag = Finder::new(b"require_authenticated_ui_bootstrap");
    let f_env_req_ui_boot = Finder::new(b"AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP");
    let f_env_csrf = Finder::new(b"ANTIGRAVITY_SERVER_CSRF_TOKEN");
    let f_stdin_bridge = Finder::new(b"read_host_bridge_token_from_stdin");
    let f_persistent = Finder::new(b"persistent_mode");
    let f_web_bundle = Finder::new(b"agy_hub_web_bundle");

    let mut buf = vec![0u8; PROBE_CHUNK_SIZE + PROBE_OVERLAP];
    let mut carry = 0usize;

    loop {
        let read = file
            .read(&mut buf[carry..])
            .with_context(|| format!("failed reading backend binary: {}", path.display()))?;
        if read == 0 {
            break;
        }
        let slice = &buf[..carry + read];

        if !caps.standalone && f_standalone.find(slice).is_some() {
            caps.standalone = true;
        }
        if !caps.hub_flag && f_hub_flag.find(slice).is_some() {
            caps.hub_flag = true;
        }
        if !caps.hub_port_flag && f_hub_port.find(slice).is_some() {
            caps.hub_port_flag = true;
        }
        if !caps.enable_sidecars && f_enable_sidecars.find(slice).is_some() {
            caps.enable_sidecars = true;
        }
        if !caps.allow_all_sidecars && f_allow_all_sidecars.find(slice).is_some() {
            caps.allow_all_sidecars = true;
        }
        if !caps.allowed_ingress_origins && f_allowed_ingress_origins.find(slice).is_some() {
            caps.allowed_ingress_origins = true;
        }
        if !caps.require_authenticated_ui_bootstrap_flag && f_req_ui_boot_flag.find(slice).is_some()
        {
            caps.require_authenticated_ui_bootstrap_flag = true;
        }
        if !caps.env_require_authenticated_ui_bootstrap && f_env_req_ui_boot.find(slice).is_some() {
            caps.env_require_authenticated_ui_bootstrap = true;
        }
        if !caps.env_csrf_token && f_env_csrf.find(slice).is_some() {
            caps.env_csrf_token = true;
        }
        if !caps.read_host_bridge_token_from_stdin && f_stdin_bridge.find(slice).is_some() {
            caps.read_host_bridge_token_from_stdin = true;
        }
        if !caps.persistent_mode && f_persistent.find(slice).is_some() {
            caps.persistent_mode = true;
        }
        if !caps.embedded_web_bundle && f_web_bundle.find(slice).is_some() {
            caps.embedded_web_bundle = true;
        }

        if read < PROBE_CHUNK_SIZE {
            break;
        }
        let total = carry + read;
        carry = PROBE_OVERLAP.min(total);
        buf.copy_within(total - carry..total, 0);
    }

    Ok(caps)
}

fn extract_exec_target_from_script(script: &str) -> Option<PathBuf> {
    for line in script.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        let after_exec = if let Some(rest) = trimmed.strip_prefix("exec ") {
            rest
        } else if let Some(idx) = trimmed.find(" exec ") {
            &trimmed[idx + " exec ".len()..]
        } else {
            continue;
        };
        let after_exec = after_exec.trim_start();
        let token = if let Some(rest) = after_exec.strip_prefix('"') {
            rest.split('"').next()?
        } else if let Some(rest) = after_exec.strip_prefix('\'') {
            rest.split('\'').next()?
        } else {
            after_exec.split_whitespace().next()?
        };
        if token.starts_with('/') {
            let candidate = PathBuf::from(token);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolves symlinks and simple `#!` shell wrapper scripts (e.g. Homebrew's `agy` wrapper)
/// so capability probing inspects the actual executable binary rather than a 120-byte script.
pub fn resolve_wrapper_target(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(meta) = std::fs::metadata(&canonical) else {
        return canonical;
    };
    if meta.len() > 64 * 1024 {
        return canonical;
    }
    let Ok(bytes) = std::fs::read(&canonical) else {
        return canonical;
    };
    if !bytes.starts_with(b"#!") {
        return canonical;
    }
    let script = String::from_utf8_lossy(&bytes);
    extract_exec_target_from_script(&script).unwrap_or(canonical)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn ls_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let static_paths: &[&str] = if cfg!(target_os = "macos") {
        &["/Applications/Antigravity.app/Contents/Resources/bin/language_server"]
    } else {
        &[
            "/opt/antigravity-language-server/language_server",
            "/opt/antigravity-server/language_server",
            "/opt/antigravity/resources/bin/language_server",
            "/usr/lib/antigravity/language_server",
        ]
    };
    for p in static_paths {
        out.push(PathBuf::from(p));
    }
    if let Some(p) = find_in_path("language_server") {
        out.push(p);
    }
    out
}

fn cli_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let static_paths: &[&str] = if cfg!(target_os = "macos") {
        &["/opt/homebrew/bin/agy", "/usr/local/bin/agy"]
    } else {
        &["/usr/bin/agy", "/usr/bin/antigravity-cli"]
    };
    for p in static_paths {
        out.push(PathBuf::from(p));
    }
    if let Some(p) = find_in_path("agy") {
        out.push(p);
    }
    out
}

fn build_discovered(kind: BackendKind, exec_path: PathBuf) -> Result<DiscoveredBackend> {
    let probe_path = resolve_wrapper_target(&exec_path);
    let capabilities = probe_binary_capabilities(&probe_path)?;
    let resolved_kind = match kind {
        BackendKind::Ls => ResolvedBackendKind::Ls,
        BackendKind::Cli => ResolvedBackendKind::Cli,
        BackendKind::Auto => {
            if capabilities.hub_flag && !capabilities.standalone {
                ResolvedBackendKind::Cli
            } else {
                ResolvedBackendKind::Ls
            }
        }
    };
    Ok(DiscoveredBackend {
        kind: resolved_kind,
        exec_path,
        probe_path,
        capabilities,
    })
}

pub fn discover_backend(kind: BackendKind, explicit: Option<PathBuf>) -> Result<DiscoveredBackend> {
    if let Some(path) = explicit {
        if !path.is_file() {
            anyhow::bail!("specified backend binary not found: {}", path.display());
        }
        return build_discovered(kind, path);
    }

    match kind {
        BackendKind::Ls => {
            for candidate in ls_candidates() {
                if candidate.is_file() {
                    return build_discovered(BackendKind::Ls, candidate);
                }
            }
            anyhow::bail!(
                "could not locate language_server binary; install antigravity-language-server or pass --ls-bin"
            );
        }
        BackendKind::Cli => {
            for candidate in cli_candidates() {
                if candidate.is_file() {
                    return build_discovered(BackendKind::Cli, candidate);
                }
            }
            anyhow::bail!(
                "could not locate agy CLI binary; install antigravity-cli or pass --ls-bin"
            );
        }
        BackendKind::Auto => {
            for candidate in ls_candidates() {
                if candidate.is_file() {
                    return build_discovered(BackendKind::Ls, candidate);
                }
            }
            for candidate in cli_candidates() {
                if candidate.is_file() {
                    return build_discovered(BackendKind::Cli, candidate);
                }
            }
            anyhow::bail!(
                "could not locate any Antigravity backend (language_server or agy); install antigravity-language-server, antigravity, or antigravity-cli, or pass --ls-bin"
            );
        }
    }
}

fn reserve_ephemeral_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .context("failed to allocate ephemeral port for cli backend")?;
    let port = listener
        .local_addr()
        .context("failed to read ephemeral listener local_addr")?
        .port();
    drop(listener);
    Ok(port)
}

pub fn build_backend_command_spec(cfg: &BackendLaunchConfig) -> Result<BackendCommandSpec> {
    let caps = &cfg.backend.capabilities;
    let mut args = Vec::new();
    let mut env = Vec::new();
    let mut expected_port = None;

    match cfg.backend.kind {
        ResolvedBackendKind::Ls => {
            args.extend([
                "--standalone".to_string(),
                "--override_ide_name".to_string(),
                "antigravity".to_string(),
                "--subclient_type".to_string(),
                "hub".to_string(),
                "--override_ide_version".to_string(),
                cfg.ide_version.clone(),
                "--override_user_agent_name".to_string(),
                "antigravity".to_string(),
                "--https_server_port".to_string(),
                "0".to_string(),
                "--http_server_port".to_string(),
                cfg.http_port.to_string(),
                "--app_data_dir".to_string(),
                cfg.app_data_dir.clone(),
                "--api_server_url".to_string(),
                LS_API_SERVER_URL.to_string(),
                "--cloud_code_endpoint".to_string(),
                LS_CLOUD_CODE_ENDPOINT.to_string(),
            ]);

            if cfg.enable_sidecars {
                if caps.enable_sidecars {
                    args.push("--enable_sidecars".to_string());
                } else {
                    warn!(
                        "backend {} does not advertise --enable_sidecars; skipping",
                        cfg.backend.probe_path.display()
                    );
                }
            }
            if cfg.allow_all_sidecars {
                if caps.allow_all_sidecars {
                    args.push("--allow_all_sidecars".to_string());
                } else {
                    warn!(
                        "backend {} does not advertise --allow_all_sidecars; skipping",
                        cfg.backend.probe_path.display()
                    );
                }
            }
            if caps.require_authenticated_ui_bootstrap_flag {
                args.push("--require_authenticated_ui_bootstrap".to_string());
            }
            if cfg.persistent_mode && caps.persistent_mode {
                args.push("--persistent_mode".to_string());
            }
            if cfg.hub_auth_secret.is_some() && caps.read_host_bridge_token_from_stdin {
                // In language_server v2.43.1, resolveStdinSecrets only populates the
                // X-Codeium-UI-Token gate (config +0x88/+0x90) from line 2 of stdin
                // when --read_host_bridge_token_from_stdin is active.
                args.push("--read_host_bridge_token_from_stdin".to_string());
            }
            if !cfg.allowed_origins.is_empty() && caps.allowed_ingress_origins {
                args.push("--allowed_ingress_origins".to_string());
                args.push(cfg.allowed_origins.join(","));
            }
            if let Some(ref gemini_dir) = cfg.gemini_dir {
                args.push("--gemini_dir".to_string());
                args.push(gemini_dir.display().to_string());
            }
            if cfg.headless {
                args.push("--headless".to_string());
            }
            if cfg.http_port != 0 {
                expected_port = Some(cfg.http_port);
            }
        }
        ResolvedBackendKind::Cli => {
            let port = if cfg.http_port != 0 {
                cfg.http_port
            } else {
                reserve_ephemeral_port()?
            };
            expected_port = Some(port);

            args.extend([
                "--hub".to_string(),
                "--hub-port".to_string(),
                port.to_string(),
                "--app_data_dir".to_string(),
                cfg.app_data_dir.clone(),
            ]);
            if let Some(ref gemini_dir) = cfg.gemini_dir {
                args.push("--gemini_dir".to_string());
                args.push(gemini_dir.display().to_string());
            }
            if cfg.hub_auth_secret.is_some() && caps.read_host_bridge_token_from_stdin {
                args.push("--read_host_bridge_token_from_stdin".to_string());
            }
            if cfg.enable_sidecars && !caps.enable_sidecars {
                warn!(
                    "using agy CLI backend ({}): --enable_sidecars is not supported in this binary; install antigravity-language-server for full sidecar support",
                    cfg.backend.probe_path.display()
                );
            }
            env.push((
                "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
                "true".to_string(),
            ));
        }
    }

    if !cfg.csrf_token.is_empty() {
        if caps.env_csrf_token {
            env.push((
                "ANTIGRAVITY_SERVER_CSRF_TOKEN".to_string(),
                cfg.csrf_token.clone(),
            ));
        } else {
            warn!(
                "backend does not advertise ANTIGRAVITY_SERVER_CSRF_TOKEN; falling back to --csrf_token argv"
            );
            args.push("--csrf_token".to_string());
            args.push(cfg.csrf_token.clone());
        }
    }

    env.push((
        "AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP".to_string(),
        "1".to_string(),
    ));
    if cfg.headless {
        env.push(("ANTIGRAVITY_VSCODE_HOST".to_string(), "1".to_string()));
    }

    // Apply user-configured passthrough env vars and flags.
    for (k, v) in &cfg.extra_env {
        env.push((k.clone(), v.clone()));
    }
    args.extend(cfg.extra_args.iter().cloned());

    Ok(BackendCommandSpec {
        program: cfg.backend.exec_path.clone(),
        args,
        env,
        expected_port,
    })
}

/// Parses `listening on <proto> port at <N> for HTTP` (case-insensitive, excluding `HTTPS`).
pub fn parse_http_port(line: &str) -> Option<u16> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("listening on ")?;
    let rest = &lower[idx + "listening on ".len()..];
    let mut parts = rest.split_whitespace();
    let _proto = parts.next()?;
    if parts.next()? != "port" {
        return None;
    }
    if parts.next()? != "at" {
        return None;
    }
    let port_str = parts.next()?;
    if parts.next()? != "for" {
        return None;
    }
    let scheme = parts.next()?;
    let trimmed_scheme = scheme.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed_scheme != "http" {
        return None;
    }
    port_str.parse::<u16>().ok()
}

/// Parses `Open in your browser: http://localhost:<N>/...` printed by `agy --hub`.
pub fn parse_cli_hub_port(line: &str) -> Option<u16> {
    let lower = line.to_ascii_lowercase();
    if !lower.contains("open in your browser") {
        return None;
    }
    for prefix in ["http://localhost:", "http://127.0.0.1:"] {
        if let Some(idx) = lower.find(prefix) {
            let rest = &lower[idx + prefix.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = digits.parse::<u16>() {
                return Some(port);
            }
        }
    }
    None
}

fn mask_secrets(line: &str, csrf_token: &str, hub_secret: Option<&str>) -> String {
    let mut out = if !csrf_token.is_empty() {
        line.replace(csrf_token, "[REDACTED]")
    } else {
        line.to_string()
    };
    if let Some(secret) = hub_secret
        && !secret.is_empty()
    {
        out = out.replace(secret, "[REDACTED]");
    }
    out
}

fn forward_stream<R>(
    reader: R,
    stream_name: &'static str,
    csrf_token: String,
    hub_secret: Option<String>,
    port_tx: std::sync::Arc<tokio::sync::Mutex<Option<oneshot::Sender<u16>>>>,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(port) = parse_http_port(&line).or_else(|| parse_cli_hub_port(&line))
                && let Some(tx) = port_tx.lock().await.take()
            {
                let _ = tx.send(port);
            }
            let masked = mask_secrets(&line, &csrf_token, hub_secret.as_deref());
            if masked.contains("ANTIGRAVITY_OPEN_URL:")
                || masked.contains("https://accounts.google.com/o/oauth2/auth")
            {
                info!(target: "backend", "[{stream_name}] AUTH: {masked}");
            } else {
                info!(target: "backend", "[{stream_name}] {masked}");
            }
        }
    })
}

async fn wait_for_tcp_port(port: u16, timeout: Duration) -> Option<u16> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(addr).await.is_ok() {
            return Some(port);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    None
}

pub async fn spawn_backend(cfg: &BackendLaunchConfig) -> Result<RunningBackend> {
    let spec = build_backend_command_spec(cfg)?;
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    info!(
        "spawning {} backend: {} (http_port={}, sidecars={}, allow_all_sidecars={}, hub_secret={}, headless={}, persistent_mode={}, extra_args={:?})",
        cfg.backend.kind.as_str(),
        spec.program.display(),
        spec.expected_port.unwrap_or(cfg.http_port),
        cfg.enable_sidecars && cfg.backend.capabilities.enable_sidecars,
        cfg.allow_all_sidecars && cfg.backend.capabilities.allow_all_sidecars,
        cfg.hub_auth_secret.is_some(),
        cfg.headless,
        cfg.persistent_mode,
        cfg.extra_args,
    );

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {}", spec.program.display()))?;

    // Write line 1 (empty host bridge token) + line 2 (per-launch UI auth secret)
    // and close stdin cleanly.
    if let Some(mut stdin) = child.stdin.take() {
        if let Some(ref secret) = cfg.hub_auth_secret {
            stdin
                .write_all(format!("\n{secret}\n").as_bytes())
                .await
                .context("failed to write UI auth secret to backend stdin")?;
            stdin
                .flush()
                .await
                .context("failed to flush UI auth secret to backend stdin")?;
        }
        drop(stdin);
    }

    let (port_tx, port_rx) = oneshot::channel::<u16>();
    let shared_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(port_tx)));

    if let Some(stdout) = child.stdout.take() {
        forward_stream(
            stdout,
            "stdout",
            cfg.csrf_token.clone(),
            cfg.hub_auth_secret.clone(),
            std::sync::Arc::clone(&shared_tx),
        );
    }
    if let Some(stderr) = child.stderr.take() {
        forward_stream(
            stderr,
            "stderr",
            cfg.csrf_token.clone(),
            cfg.hub_auth_secret.clone(),
            std::sync::Arc::clone(&shared_tx),
        );
    }

    let expected_port = spec.expected_port;
    let port = tokio::select! {
        res = tokio::time::timeout(LS_STARTUP_TIMEOUT, port_rx) => {
            match res {
                Ok(Ok(p)) => p,
                Ok(Err(_)) => anyhow::bail!("backend closed stdout/stderr before reporting its HTTP port"),
                Err(_) => {
                    let _ = child.kill().await;
                    anyhow::bail!("timed out waiting {}s for backend HTTP port", LS_STARTUP_TIMEOUT.as_secs());
                }
            }
        }
        Some(p) = async {
            match expected_port {
                Some(p) if cfg.backend.kind == ResolvedBackendKind::Cli => {
                    wait_for_tcp_port(p, LS_STARTUP_TIMEOUT).await
                }
                _ => std::future::pending().await,
            }
        } => p,
        status = child.wait() => {
            anyhow::bail!("backend exited before reporting its HTTP port: {status:?}");
        }
    };

    info!(
        "{} backend listening on 127.0.0.1:{port}",
        cfg.backend.kind.as_str()
    );
    Ok(RunningBackend { port, child })
}

/// Replaces the current process image with the configured backend (for systemd ExecStart).
pub fn exec_backend(cfg: &BackendLaunchConfig) -> Result<()> {
    let spec = build_backend_command_spec(cfg)?;
    let mut cmd = std::process::Command::new(&spec.program);
    cmd.args(&spec.args);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    info!(
        "exec-ing {} backend: {} (args={:?})",
        cfg.backend.kind.as_str(),
        spec.program.display(),
        spec.args
    );

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(anyhow::anyhow!(
            "failed to exec backend {}: {err}",
            spec.program.display()
        ))
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .with_context(|| format!("failed to run backend {}", spec.program.display()))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_http_port_matches_http_and_ignores_https() {
        assert_eq!(
            parse_http_port(
                "I1226 16:00:00 server.go:123] Language server listening on random port at 54321 for HTTP"
            ),
            Some(54321)
        );
        assert_eq!(
            parse_http_port("Language server listening on fixed port at 42000 for HTTP."),
            Some(42000)
        );
        assert_eq!(
            parse_http_port("Language server listening on random port at 54322 for HTTPS (gRPC)"),
            None
        );
        assert_eq!(parse_http_port("unrelated log line"), None);
    }

    #[test]
    fn test_parse_cli_hub_port() {
        assert_eq!(
            parse_cli_hub_port("  ➜  Open in your browser:  http://localhost:19400/#t=abc123"),
            Some(19400)
        );
        assert_eq!(
            parse_cli_hub_port("Open in your browser: http://127.0.0.1:4400/"),
            Some(4400)
        );
        assert_eq!(parse_cli_hub_port("unrelated log line"), None);
    }

    #[test]
    fn test_extract_exec_target_from_script() {
        let script = "#!/bin/bash\nAGY_CLI_DISABLE_AUTO_UPDATE=\"true\" exec \"/bin/sh\" \"$@\"\n";
        assert_eq!(
            extract_exec_target_from_script(script),
            Some(PathBuf::from("/bin/sh"))
        );
    }

    #[test]
    fn test_build_command_spec_ls_and_cli_passthrough() {
        let mut extra_env = BTreeMap::new();
        extra_env.insert("CUSTOM_KEY".to_string(), "CUSTOM_VAL".to_string());

        let ls_cfg = BackendLaunchConfig {
            backend: DiscoveredBackend {
                kind: ResolvedBackendKind::Ls,
                exec_path: PathBuf::from("/opt/ls"),
                probe_path: PathBuf::from("/opt/ls"),
                capabilities: BackendCapabilities {
                    standalone: true,
                    enable_sidecars: true,
                    allow_all_sidecars: true,
                    require_authenticated_ui_bootstrap_flag: true,
                    env_csrf_token: true,
                    read_host_bridge_token_from_stdin: true,
                    ..Default::default()
                },
            },
            http_port: 42000,
            csrf_token: "csrf".to_string(),
            hub_auth_secret: Some("secret".to_string()),
            gemini_dir: None,
            app_data_dir: "antigravity".to_string(),
            ide_version: "2.43.1".to_string(),
            allowed_origins: vec![],
            enable_sidecars: true,
            allow_all_sidecars: true,
            headless: false,
            persistent_mode: false,
            extra_args: vec!["--locale".to_string(), "zh-CN".to_string()],
            extra_env: extra_env.clone(),
        };
        let ls_spec = build_backend_command_spec(&ls_cfg).unwrap();
        assert!(ls_spec.args.contains(&"--enable_sidecars".to_string()));
        assert!(ls_spec.args.contains(&"--allow_all_sidecars".to_string()));
        assert!(
            ls_spec
                .args
                .contains(&"--read_host_bridge_token_from_stdin".to_string())
        );
        assert!(
            ls_spec
                .args
                .ends_with(&["--locale".to_string(), "zh-CN".to_string()])
        );
        assert!(
            ls_spec
                .env
                .contains(&("CUSTOM_KEY".to_string(), "CUSTOM_VAL".to_string()))
        );

        let cli_cfg = BackendLaunchConfig {
            backend: DiscoveredBackend {
                kind: ResolvedBackendKind::Cli,
                exec_path: PathBuf::from("/usr/bin/agy"),
                probe_path: PathBuf::from("/usr/bin/agy"),
                capabilities: BackendCapabilities {
                    hub_flag: true,
                    hub_port_flag: true,
                    env_csrf_token: true,
                    read_host_bridge_token_from_stdin: true,
                    ..Default::default()
                },
            },
            http_port: 19400,
            csrf_token: "csrf".to_string(),
            hub_auth_secret: Some("secret".to_string()),
            gemini_dir: None,
            app_data_dir: "antigravity".to_string(),
            ide_version: "2.43.1".to_string(),
            allowed_origins: vec![],
            enable_sidecars: true,
            allow_all_sidecars: true,
            headless: false,
            persistent_mode: false,
            extra_args: vec!["--verbose".to_string()],
            extra_env,
        };
        let cli_spec = build_backend_command_spec(&cli_cfg).unwrap();
        assert!(cli_spec.args.starts_with(&[
            "--hub".to_string(),
            "--hub-port".to_string(),
            "19400".to_string()
        ]));
        assert!(!cli_spec.args.contains(&"--enable_sidecars".to_string()));
        assert!(
            cli_spec
                .args
                .contains(&"--read_host_bridge_token_from_stdin".to_string())
        );
        assert_eq!(cli_spec.args.last().map(String::as_str), Some("--verbose"));
        assert_eq!(cli_spec.expected_port, Some(19400));
    }
}
