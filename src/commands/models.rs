//! `quome models connect | status | disconnect | serve`: pair this computer with an
//! organization so it can serve its local models to the org.
use clap::{Args, Subcommand};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::cloud::api::CloudApi;
use crate::cloud::auth::TokenSource;
use crate::cloud::clients::runner::CommandRunner;
use crate::cloud::keys::{AgentKey, KeyStore};
use crate::cloud::state::CloudState;
use crate::commands::connect::{self, Deps, Options};
use crate::errors::{QuomeError, Result};
use crate::machine::config::{self, MachineConfig, ServerKind, MAX_CONCURRENCY, PROFILE};
use crate::machine::service;
use crate::machine::tunnel::{self, AdvertFn, Stop, Timing, TokenFn, TunnelDeps};

/// Warn this many days before the delegation ends.
const EXPIRY_WARN_DAYS: i64 = 7;
const SCOPE: &str = "models_serve";

#[derive(Subcommand)]
pub enum ModelsCommands {
    /// Pair this computer with an organization to serve its local models
    Connect(ConnectArgs),
    /// Show this machine's connection, settings and what the platform sees
    Status(JsonArgs),
    /// Revoke this machine and forget its connection
    Disconnect(JsonArgs),
    /// Serve this machine's models to the organization
    Serve {
        /// Install it as a background service that starts at login
        #[arg(long)]
        install: bool,
        /// Remove the background service
        #[arg(long)]
        uninstall: bool,
        /// Log as JSON lines
        #[arg(long)]
        json_logs: bool,
    },
    /// Download the pool server through the platform
    Download(super::models_download::DownloadArgs),
}

#[derive(Args)]
pub struct ConnectArgs {
    #[arg(help = connect::API_URL_HELP)]
    api_url: Option<String>,
    /// Organization (slug) this machine serves
    #[arg(long)]
    org: Option<String>,
    /// Name shown for this machine (default: this computer's short hostname)
    #[arg(long)]
    name: Option<String>,
    /// Local server: ollama, vllm, llama.cpp, mlx or quexo
    #[arg(long, value_parser = ServerKind::parse)]
    server: Option<ServerKind>,
    /// URL of the local server (plain http only to this computer)
    #[arg(long)]
    url: Option<String>,
    /// Most requests served at once (1 to 64)
    #[arg(long)]
    max_concurrency: Option<u32>,
    /// Console URL (default: the API URL with `api.` replaced by `console.`)
    #[arg(long)]
    console: Option<String>,
    /// Issuer URL (default: the API URL with `api.` replaced by `auth.`)
    #[arg(long)]
    issuer: Option<String>,
    /// Disconnect an existing machine connection first
    #[arg(long)]
    replace: bool,
    /// Output as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct JsonArgs {
    /// Output as JSON
    #[arg(long)]
    json: bool,
}

pub struct ConnectOpts {
    pub api_url: String,
    pub org: Option<String>,
    pub name: Option<String>,
    pub server: Option<ServerKind>,
    pub url: Option<String>,
    pub max_concurrency: Option<u32>,
    pub console: Option<String>,
    pub issuer: Option<String>,
    pub replace: bool,
}

#[derive(Debug)]
pub struct Connected {
    pub org_slug: String,
    pub org_id: String,
    pub name: String,
    pub expires_at: String,
    pub config: MachineConfig,
}

fn short_hostname(hostname: &str) -> String {
    let short = hostname.split('.').next().unwrap_or("").trim();
    if short.is_empty() {
        "This machine".into()
    } else {
        short.into()
    }
}

/// Flags over the existing file over the defaults.
fn merged_config(o: &ConnectOpts, existing: MachineConfig) -> Result<MachineConfig> {
    let mut c = existing;
    if let Some(kind) = o.server {
        if kind != c.server && o.url.is_none() {
            c.url = kind.default_url().into();
        }
        c.server = kind;
    }
    if let Some(u) = &o.url {
        c.url = u.clone();
    }
    if let Some(n) = o.max_concurrency {
        c.max_concurrency = n;
    }
    if !(1..=MAX_CONCURRENCY).contains(&c.max_concurrency) {
        return Err(QuomeError::Usage(format!(
            "--max-concurrency must be between 1 and {MAX_CONCURRENCY}"
        )));
    }
    config::validate_local_url(&c.url)?;
    Ok(c)
}

fn has_machine_profile(home: &Path) -> Result<bool> {
    Ok(CloudState::load_from(home)?.profiles.contains_key(PROFILE))
}

pub async fn connect(o: ConnectOpts, deps: &Deps<'_>) -> Result<Connected> {
    let cfg_path = config::config_path(&deps.home, deps.env);
    let cfg = merged_config(&o, config::load(&cfg_path)?)?;

    if has_machine_profile(&deps.home)? {
        if !o.replace {
            return Err(QuomeError::Usage(
                "This machine is already connected. Run `quome models disconnect` first.".into(),
            ));
        }
        disconnect(&deps.home, deps.store, deps.say, deps.runner).await?;
    }

    let opts = Options {
        api_url: o.api_url,
        name: Some(o.name.unwrap_or_else(|| short_hostname(&deps.hostname))),
        profile: PROFILE.into(),
        profile_given: true,
        console: o.console,
        issuer: o.issuer,
        no_mcp: true,
        clients: vec![],
        scopes: vec![SCOPE.into()],
        org: o.org,
        hybrid: false,
    };
    let out = connect::run(opts, deps).await.map_err(|e| match e {
        QuomeError::CloudNotYetConnected => QuomeError::Usage(
            "The approval was not recorded. Only an Owner or Admin can approve a machine, \
             and the organization's machine limit applies; the browser page shows why."
                .into(),
        ),
        e => e,
    })?;
    config::save(&cfg_path, &cfg)?;
    Ok(Connected {
        org_slug: out.profile.org_slug,
        org_id: out.profile.org_id,
        name: out.profile.agent_name,
        expires_at: out.profile.expires_at,
        config: cfg,
    })
}

fn api_for(home: &Path, store: &dyn KeyStore) -> Result<Option<CloudApi>> {
    let st = CloudState::load_from(home)?;
    let Some(p) = st.profiles.get(PROFILE) else {
        return Ok(None);
    };
    let (key, vrc) = AgentKey::load_from(store, PROFILE)?;
    Ok(Some(CloudApi::new(p, TokenSource::new(p, key, vrc))))
}

fn key_file_mode(home: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = crate::cloud::state::quome_dir(home).join(format!("cloud-{PROFILE}.key"));
        let m = std::fs::metadata(p).ok()?.permissions().mode();
        Some(format!("{:04o}", m & 0o7777))
    }
    #[cfg(not(unix))]
    {
        let _ = home;
        None
    }
}

/// Whole days until `expires_at`, rounded up; `None` when it cannot be read.
fn days_left(expires_at: &str) -> Option<i64> {
    let end = chrono::DateTime::parse_from_rfc3339(expires_at).ok()?;
    let secs = (end.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
    Some(if secs <= 0 {
        0
    } else {
        (secs + 86_399) / 86_400
    })
}

fn expiry_warning(expires_at: &str) -> Option<String> {
    let d = days_left(expires_at)?;
    if d > EXPIRY_WARN_DAYS {
        return None;
    }
    if d == 0 {
        return Some(
            "This machine's approval has expired — run `quome models connect --replace`.".into(),
        );
    }
    Some(format!(
        "This machine's approval expires in {d} day{} — run `quome models connect --replace` before then",
        if d == 1 { "" } else { "s" }
    ))
}

/// Text (or JSON) to print and the exit code.
pub async fn status(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    store: &dyn KeyStore,
    json: bool,
) -> Result<(String, i32)> {
    let st = match CloudState::load_from(home) {
        Ok(st) => st,
        Err(e) if json => {
            return Ok((
                serde_json::to_string_pretty(&serde_json::json!({
                    "connected": false, "api": null, "org": null, "server": null,
                    "error": e.to_string(),
                }))?,
                0,
            ))
        }
        Err(e) => return Err(e),
    };
    let Some(p) = st.profiles.get(PROFILE).cloned() else {
        return Ok(if json {
            (
                serde_json::to_string_pretty(&serde_json::json!({
                    "connected": false, "api": null, "org": null, "server": null,
                }))?,
                0,
            )
        } else {
            (
                "This machine is not connected. Run `quome models connect`.".into(),
                1,
            )
        });
    };
    let cfg = config::load(&config::config_path(home, env));
    let installed = service::installed(home);
    let mode = key_file_mode(home);
    let days = days_left(&p.expires_at);
    let warning = expiry_warning(&p.expires_at);

    // The platform's view; any failure is reported, never raised.
    let remote: serde_json::Value = match api_for(home, store) {
        Ok(Some(api)) => match api.models_machine_self().await {
            Ok(m) => serde_json::json!({
                "id": m.id, "name": m.name, "state": m.state, "connected": m.connected,
                "since": m.since, "delegation_expires_at": m.delegation_expires_at,
                "approved_by": m.approved_by,
            }),
            Err(QuomeError::NotFound(_)) => "unknown".into(),
            Err(e) => serde_json::json!({ "error": e.to_string() }),
        },
        Ok(None) => "unknown".into(),
        Err(e) => serde_json::json!({ "error": e.to_string() }),
    };

    // The local server's view; a failure is a fact, never an error.
    let local: serde_json::Value = match &cfg {
        Ok(c) => {
            let pr = crate::machine::probe::probe(&crate::machine::probe::client(), c).await;
            serde_json::json!({
                "server": c.server.name(), "url": c.url, "healthy": pr.healthy,
                "models": pr.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
                "responses_supported": pr.responses_supported,
            })
        }
        Err(_) => serde_json::Value::Null,
    };

    if json {
        let (server, conf) = match &cfg {
            Ok(c) => (
                serde_json::json!(c.server.name()),
                serde_json::json!({
                    "url": c.url, "max_concurrency": c.max_concurrency,
                    "api_key_file": c.api_key_file,
                }),
            ),
            Err(e) => (
                serde_json::Value::Null,
                serde_json::json!({ "error": e.to_string() }),
            ),
        };
        let v = serde_json::json!({
            "connected": true,
            "api": p.api_url,
            "org": p.org_slug,
            "server": server,
            "org_id": p.org_id,
            "name": p.agent_name,
            "expires_at": p.expires_at,
            "expires_in_days": days,
            "config": conf,
            "key_file_mode": mode,
            "service_installed": installed,
            "remote": remote,
            "local": local,
        });
        return Ok((serde_json::to_string_pretty(&v)?, 0));
    }

    let mut out = format!(
        "Model machine\n  Name:    {}\n  Org:     {}\n  API:     {}\n  Expires: {}",
        p.agent_name,
        p.org_slug,
        p.api_url,
        p.expires_at.split('T').next().unwrap_or(&p.expires_at)
    );
    match &cfg {
        Ok(c) => out.push_str(&format!(
            "\n  Server:  {} at {} (up to {} at once)",
            c.server.name(),
            c.url,
            c.max_concurrency
        )),
        Err(e) => out.push_str(&format!("\n  Config:  {e}")),
    }
    if let Some(l) = local.as_object() {
        let n = l["models"].as_array().map_or(0, Vec::len);
        out.push_str(&format!(
            "\n  Local server: {} at {} — {}",
            l["server"].as_str().unwrap_or(""),
            l["url"].as_str().unwrap_or(""),
            if l["healthy"].as_bool() == Some(true) {
                format!("healthy, {n} model{}", if n == 1 { "" } else { "s" })
            } else {
                "not answering".to_string()
            }
        ));
    }
    out.push_str(&format!(
        "\n  Key:     {}\n  Service: {}",
        mode.map_or("missing".to_string(), |m| format!("file, mode {m}")),
        if installed {
            "installed"
        } else {
            "not installed"
        }
    ));
    match &remote {
        serde_json::Value::String(_) => out.push_str("\n  Platform: unknown"),
        v if v.get("error").is_some() => out.push_str(&format!(
            "\n  Platform: {}",
            v["error"].as_str().unwrap_or("")
        )),
        v => out.push_str(&format!(
            "\n  Platform: {} ({})",
            v["state"].as_str().unwrap_or(""),
            if v["connected"].as_bool() == Some(true) {
                "connected"
            } else {
                "not connected"
            }
        )),
    }
    if let Some(w) = warning {
        out.push_str(&format!("\n\n{w}"));
    }
    Ok((out, 0))
}

#[derive(Debug, Default)]
pub struct Disconnected {
    pub was_connected: bool,
    pub revoked: bool,
    pub revoke_error: Option<String>,
}

/// Revoke on the platform (a failure is reported, not fatal), then delete the key
/// and the `models` profile. The default profile is left alone.
pub async fn disconnect(
    home: &Path,
    store: &dyn KeyStore,
    say: &dyn Fn(&str),
    run: &dyn CommandRunner,
) -> Result<Disconnected> {
    let mut report = Disconnected::default();
    let mut st = CloudState::load_from(home)?;
    report.was_connected = st.profiles.contains_key(PROFILE);
    if report.was_connected {
        let revoked = match api_for(home, store) {
            Ok(Some(api)) => {
                tokio::time::timeout(Duration::from_secs(30), api.models_machine_revoke())
                    .await
                    .unwrap_or_else(|_| Err(QuomeError::Usage("the request timed out".into())))
            }
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        match revoked {
            Ok(()) => report.revoked = true,
            Err(e) => {
                say(&format!(
                    "Could not revoke on the platform: {e}; revoke it in Models › Machines"
                ));
                report.revoke_error = Some(e.to_string());
            }
        }
    }
    // The background service goes with the connection; a failure is reported, not fatal.
    if service::installed(home) {
        let gone = service::current_uid(run).and_then(|uid| service::uninstall(home, run, uid));
        if let Err(e) = gone {
            say(&format!("Could not remove the background service: {e}"));
        }
    }
    store.delete(PROFILE)?;
    if report.was_connected {
        st.profiles.remove(PROFILE);
        if st.default == PROFILE {
            st.default = st.first_user_profile().unwrap_or_default();
        }
        st.save_to(home)?;
    }
    Ok(report)
}

/// How `quome models serve` ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Served {
    NotConnected,
    Stopped(Stop),
}

/// 0 = stop for good (not connected, revoked, a stop signal); 3 = the binary
/// was upgraded, so the service manager starts the new one.
pub fn serve_exit_code(s: &Served) -> i32 {
    match s {
        Served::Stopped(Stop::Upgraded) => 3,
        _ => 0,
    }
}

const DISCONNECTED: &str = "This machine was disconnected — run `quome models connect` again";

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `"Bearer …"` from the config's `api_key_file`, read once at start.
fn local_auth(c: &MachineConfig) -> Result<Option<String>> {
    let Some(f) = &c.api_key_file else {
        return Ok(None);
    };
    let k = std::fs::read_to_string(f)
        .map_err(|e| QuomeError::Usage(format!("cannot read api_key_file {}: {e}", f.display())))?;
    let k = k.trim();
    if k.is_empty() {
        return Err(QuomeError::Usage(format!(
            "api_key_file {} is empty",
            f.display()
        )));
    }
    Ok(Some(format!("Bearer {k}")))
}

/// The local server's URL without credentials, query or fragment, for logs.
fn loggable_url(raw: &str) -> String {
    match url::Url::parse(raw.trim()) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => "<invalid>".into(),
    }
}

/// Serve this machine's models over the tunnel until a permanent stop.
/// `runner` reads the machine's memory and accelerator for adverts.
pub async fn serve(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    store: &dyn KeyStore,
    runner: Arc<dyn CommandRunner + Send + Sync>,
    timing: Timing,
    program: Option<std::path::PathBuf>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<Served> {
    use crate::machine::{advert, log, pool_server, probe, proxy};

    let st = CloudState::load_from(home)?;
    let Some(p) = st.profiles.get(PROFILE).cloned() else {
        return Ok(Served::NotConnected);
    };
    // A profile without its key file is as good as not connected: nothing a
    // restart could fix, so stop for good rather than loop under the service.
    if !crate::cloud::state::quome_dir(home)
        .join(format!("cloud-{PROFILE}.key"))
        .exists()
    {
        return Ok(Served::NotConnected);
    }
    let local_config = |e: QuomeError| {
        QuomeError::Usage(format!(
            "{e}. Fix models.toml or run `quome models connect --replace` \
             (the service retries every 10 s)."
        ))
    };
    let cfg = config::load(&config::config_path(home, env)).map_err(local_config)?;
    let local = config::validate_local_url(&cfg.url).map_err(local_config)?;
    let local_auth = local_auth(&cfg).map_err(local_config)?;
    let Some(api) = api_for(home, store)? else {
        return Ok(Served::NotConnected);
    };
    let api = Arc::new(api);
    let state = Arc::new(proxy::ProxyState {
        verifier: tokio::sync::Mutex::new(None),
        local,
        local_auth,
        client: proxy::local_client(),
        slots: tokio::sync::Semaphore::new(cfg.max_concurrency as usize),
        responses_supported: std::sync::atomic::AtomicBool::new(false),
        clock: unix_now,
    });

    let token: TokenFn = Arc::new(move || {
        let api = api.clone();
        Box::pin(async move { api.models_token().await })
    });
    let advert_fn: AdvertFn = {
        let cfg = cfg.clone();
        let state = state.clone();
        let client = probe::client();
        Arc::new(move || {
            let (cfg, state, client) = (cfg.clone(), state.clone(), client.clone());
            let runner = runner.clone();
            Box::pin(async move {
                let facts = tokio::task::spawn_blocking(move || advert::collect(&*runner))
                    .await
                    .unwrap_or_else(|_| advert::SystemFacts {
                        accelerator: "cpu".into(),
                        ..Default::default()
                    });
                let pr = probe::probe(&client, &cfg).await;
                state
                    .responses_supported
                    .store(pr.responses_supported, std::sync::atomic::Ordering::SeqCst);
                let advert = probe::advert(&facts, &pr, &cfg);
                if cfg.server == ServerKind::Quexo {
                    if let Ok(base) = url::Url::parse(&cfg.url) {
                        let pool = pool_server::pool_advert(&client, &base).await;
                        return pool_server::apply(advert, pool);
                    }
                }
                advert
            })
        })
    };

    log::event(
        "serving",
        &[
            ("org", p.org_slug.clone()),
            ("server", cfg.server.name().to_string()),
            ("url", loggable_url(&cfg.url)),
        ],
    );
    let deps = TunnelDeps {
        token,
        advert: advert_fn,
        audience: p.agent_principal.clone(),
        fallback_url: format!("wss://models.{}/{}/machine", p.apps_domain, p.org_slug),
        timing,
        program,
        shutdown,
    };
    Ok(Served::Stopped(tunnel::run(deps, state).await))
}

/// The path this process was started from (as typed or found on PATH), so a
/// package upgrade that repoints it is noticed.
pub(crate) fn program_path() -> Option<std::path::PathBuf> {
    let argv0 = std::path::PathBuf::from(std::env::args_os().next()?);
    if argv0.components().count() > 1 {
        return std::path::absolute(&argv0).ok();
    }
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|d| d.join(&argv0))
                .find(|c| c.is_file())
        })
        .or_else(|| std::env::current_exe().ok())
}

/// SIGTERM or SIGINT.
pub(crate) async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// `serve --install`: refuses unless connected; never starts a foreground serve.
pub fn install_service(
    home: &Path,
    run: &dyn CommandRunner,
    program: &Path,
    say: &dyn Fn(&str),
) -> Result<()> {
    if !has_machine_profile(home)? {
        return Err(QuomeError::Usage(
            "This machine is not connected. Run `quome models connect` first.".into(),
        ));
    }
    let uid = service::current_uid(run)?;
    service::install(home, run, program, uid)?;
    say(&format!(
        "Installed the background service ({}).",
        program.display()
    ));
    if !cfg!(target_os = "macos") {
        let user = service::current_user(run);
        say(&format!(
            "To keep it running after you log out: `loginctl enable-linger {user}`"
        ));
    }
    Ok(())
}

/// `serve --uninstall`.
pub fn uninstall_service(home: &Path, run: &dyn CommandRunner, say: &dyn Fn(&str)) -> Result<()> {
    if !service::installed(home) {
        say("The background service is not installed.");
        return Ok(());
    }
    let uid = service::current_uid(run)?;
    service::uninstall(home, run, uid)?;
    say("Removed the background service.");
    Ok(())
}

/// This binary as the unit should start it.
pub(crate) fn unit_program() -> Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    let on_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("quome"))
            .find(|c| c.is_file())
    });
    Ok(service::service_program(&exe, on_path.as_deref()))
}

async fn execute_serve(install: bool, uninstall: bool, json_logs: bool) -> Result<()> {
    if install && uninstall {
        return Err(QuomeError::Usage(
            "Use --install or --uninstall, not both.".into(),
        ));
    }
    if install || uninstall {
        let home = home()?;
        let say = |m: &str| println!("{m}");
        let run = crate::cloud::clients::runner::RealRunner;
        return if install {
            install_service(&home, &run, &unit_program()?, &say)
        } else {
            uninstall_service(&home, &run, &say)
        };
    }
    crate::machine::log::set_json(json_logs);
    let home = home()?;
    let store = config::key_store(&home);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop_signal().await;
        crate::machine::log::event("stopping", &[]);
        let _ = stop_tx.send(true);
    });
    let out = serve(
        &home,
        &crate::cloud::clients::real_env,
        &store,
        Arc::new(crate::cloud::clients::runner::RealRunner),
        Timing::default(),
        program_path(),
        stop_rx,
    )
    .await?;
    match &out {
        Served::NotConnected => println!("Not connected. Run `quome models connect`."),
        Served::Stopped(Stop::Revoked | Stop::MissingCapability) => println!("{DISCONNECTED}"),
        Served::Stopped(Stop::Upgraded) => crate::machine::log::event("upgraded", &[]),
        Served::Stopped(Stop::Shutdown) => crate::machine::log::event("stopped", &[]),
    }
    let code = serve_exit_code(&out);
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn home() -> Result<std::path::PathBuf> {
    dirs::home_dir().ok_or_else(|| QuomeError::CloudState("cannot find home directory".into()))
}

pub async fn execute(command: ModelsCommands) -> Result<()> {
    match command {
        ModelsCommands::Connect(a) => execute_connect(a).await,
        ModelsCommands::Status(a) => {
            let home = home()?;
            let store = config::key_store(&home);
            let (out, code) =
                status(&home, &crate::cloud::clients::real_env, &store, a.json).await?;
            println!("{out}");
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        ModelsCommands::Disconnect(a) => {
            let home = home()?;
            let store = config::key_store(&home);
            let json = a.json;
            let say = move |s: &str| {
                if json {
                    eprintln!("{s}");
                } else {
                    println!("{s}");
                }
            };
            let r = disconnect(
                &home,
                &store,
                &say,
                &crate::cloud::clients::runner::RealRunner,
            )
            .await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "disconnected": r.was_connected,
                        "revoked": r.revoked,
                        "revoke_error": r.revoke_error,
                    }))?
                );
            } else if r.was_connected {
                println!("Disconnected this machine.");
            } else {
                println!("This machine was not connected.");
            }
            Ok(())
        }
        ModelsCommands::Serve {
            install,
            uninstall,
            json_logs,
        } => execute_serve(install, uninstall, json_logs).await,
        ModelsCommands::Download(a) => super::models_download::execute(a).await,
    }
}

async fn execute_connect(a: ConnectArgs) -> Result<()> {
    let home = home()?;
    let store = config::key_store(&home);
    let json = a.json;
    let say = move |s: &str| {
        if json {
            eprintln!("{s}");
        } else {
            println!("{s}");
        }
    };
    let deps = Deps {
        home,
        store: &store,
        open: &connect::open_browser,
        claude: &connect::RealClaude {
            program: "claude".into(),
        },
        runner: &crate::cloud::clients::runner::RealRunner,
        on_path: &crate::cloud::clients::paths::on_real_path,
        env: &crate::cloud::clients::real_env,
        say: &say,
        hostname: gethostname::gethostname().to_string_lossy().into_owned(),
        listen_timeout: crate::cloud::loopback::TIMEOUT,
        retry_interval: connect::RETRY_INTERVAL,
        retry_total: connect::RETRY_TOTAL,
    };
    let (api_url, reconnecting) = connect::resolve_api_url(a.api_url, &deps.home, PROFILE)?;
    if let Some(line) = reconnecting {
        say(&line);
    }
    let c = connect(
        ConnectOpts {
            api_url,
            org: a.org,
            name: a.name,
            server: a.server,
            url: a.url,
            max_concurrency: a.max_concurrency,
            console: a.console,
            issuer: a.issuer,
            replace: a.replace,
        },
        &deps,
    )
    .await?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "connected": true,
                "profile": PROFILE,
                "name": c.name,
                "org": c.org_slug,
                "org_id": c.org_id,
                "expires_at": c.expires_at,
                "server": c.config.server.name(),
                "url": c.config.url,
                "max_concurrency": c.config.max_concurrency,
                "next": "quome models serve",
                "next_at_login": "quome models serve --install",
            }))?
        );
    } else {
        println!(
            "Connected {} to org {} (serving {} at {}).",
            c.name,
            c.org_slug,
            c.config.server.name(),
            c.config.url
        );
        println!("Next: `quome models serve` (serves until you stop it).");
        println!(
            "To keep serving in the background and at every login: `quome models serve --install`."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::keys::FileStore;
    use crate::cloud::state::Profile;
    use std::cell::RefCell;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount_platform(s: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"token_endpoint": format!("{}/oauth/token", s.uri())}),
            ))
            .mount(s)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "AT", "token_type": "Bearer", "expires_in": 3600
            })))
            .mount(s)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": null, "email": null, "display_name": null,
                "orgs": [{"id": "org-1", "slug": "acme", "name": "Acme", "role": "admin"}],
                "principal_kind": "agent", "apps_domain": "apps.example",
                "api_origin": "https://x"
            })))
            .mount(s)
            .await;
    }

    /// The "browser": delivers the delegation to the loopback listener.
    fn page(url: &str) {
        let parsed = reqwest::Url::parse(url).unwrap();
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        let cb = format!("http://127.0.0.1:{}/callback", q["port"]);
        let ok = serde_json::json!({"state": q["state"], "vrc": "VRC-1", "delegation_id": "del-1",
            "agent_principal": "agent-principal", "expires_at": "2027-01-02T03:04:05Z"});
        tokio::spawn(async move {
            reqwest::Client::new()
                .post(&cb)
                .json(&ok)
                .send()
                .await
                .unwrap();
        });
    }

    struct Harness {
        home: tempfile::TempDir,
        opened: RefCell<Vec<String>>,
        said: RefCell<Vec<String>>,
        runner: crate::cloud::clients::runner::fake::Fake,
        claude: NoClaude,
    }

    struct NoClaude(std::sync::atomic::AtomicUsize);
    impl connect::ClaudeRunner for NoClaude {
        fn run(&self, _: &[String]) -> connect::ClaudeResult {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            connect::ClaudeResult::NotFound
        }
    }

    impl Harness {
        fn new() -> Harness {
            Harness {
                home: tempfile::tempdir().unwrap(),
                opened: RefCell::new(vec![]),
                said: RefCell::new(vec![]),
                runner: crate::cloud::clients::runner::fake::Fake::new(|_, _| {
                    crate::cloud::clients::runner::fake::ok("")
                }),
                claude: NoClaude(Default::default()),
            }
        }

        fn store(&self) -> FileStore {
            config::key_store(self.home.path())
        }

        async fn connect(
            &self,
            s: &MockServer,
            edit: impl Fn(&mut ConnectOpts),
        ) -> Result<Connected> {
            let store = self.store();
            let say = |m: &str| self.said.borrow_mut().push(m.to_string());
            let open = |u: &str| {
                self.opened.borrow_mut().push(u.to_string());
                page(u);
                Ok(())
            };
            let deps = Deps {
                home: self.home.path().to_path_buf(),
                store: &store,
                open: &open,
                claude: &self.claude,
                runner: &self.runner,
                on_path: &|_: &str| true,
                env: &crate::cloud::clients::no_env,
                say: &say,
                hostname: "studio.local".into(),
                listen_timeout: Duration::from_secs(20),
                retry_interval: Duration::from_millis(20),
                retry_total: Duration::from_secs(5),
            };
            let mut o = ConnectOpts {
                api_url: s.uri(),
                org: None,
                name: None,
                server: None,
                url: None,
                max_concurrency: None,
                console: Some("https://console.example".into()),
                issuer: Some(s.uri()),
                replace: false,
            };
            edit(&mut o);
            connect(o, &deps).await
        }
    }

    fn seed_default(home: &Path, store: &FileStore) {
        let p = Profile {
            edition: "cloud".into(),
            api_url: "https://api.quome.cloud".into(),
            console_url: "https://console.quome.cloud".into(),
            issuer: "https://auth.quome.cloud".into(),
            agent_name: "a".into(),
            agent_principal: "p".into(),
            kid: "k".into(),
            jkt: "j".into(),
            delegation_id: "d".into(),
            expires_at: "2027-01-01T00:00:00Z".into(),
            org_id: "o".into(),
            org_slug: "s".into(),
            apps_domain: "x".into(),
        };
        let mut st = CloudState {
            default: "cloud".into(),
            ..Default::default()
        };
        st.profiles.insert("cloud".into(), p);
        st.save_to(home).unwrap();
        store.put("cloud", "default-key").unwrap();
    }

    #[tokio::test]
    async fn models_connect_uses_its_own_profile_and_file_store() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        let h = Harness::new();
        seed_default(h.home.path(), &h.store());
        let c = h.connect(&s, |_| {}).await.unwrap();
        assert_eq!((c.org_slug.as_str(), c.name.as_str()), ("acme", "studio"));

        let url = reqwest::Url::parse(&h.opened.borrow()[0]).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q["scope"], "models_serve");
        assert_eq!(q["name"], "studio");

        let key = h.home.path().join(".quome/cloud-models.key");
        assert!(key.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let st = CloudState::load_from(h.home.path()).unwrap();
        assert!(st.profiles.contains_key("models"));
        assert_eq!(st.default, "cloud");
        assert_eq!(h.store().get("cloud").unwrap(), "default-key");
        assert!(h.runner.calls().is_empty());
        assert_eq!(h.claude.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        let cfg = config::load(&config::config_path(h.home.path(), &|_| None)).unwrap();
        assert_eq!(cfg, MachineConfig::default());
    }

    #[tokio::test]
    async fn a_first_machine_connection_does_not_become_the_default_profile() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        let h = Harness::new();
        h.connect(&s, |o| o.server = Some(ServerKind::Quexo))
            .await
            .unwrap();
        assert_eq!(CloudState::load_from(h.home.path()).unwrap().default, "");
        let cfg = config::load(&config::config_path(h.home.path(), &|_| None)).unwrap();
        assert_eq!(cfg.server, ServerKind::Quexo);
        assert_eq!(cfg.url, "http://127.0.0.1:52415");
    }

    #[tokio::test]
    async fn models_connect_refuses_when_connected_without_replace() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        Mock::given(method("DELETE"))
            .and(path("/api/v1/orgs/org-1/models/machines/me"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&s)
            .await;
        let h = Harness::new();
        h.connect(&s, |_| {}).await.unwrap();
        let e = h.connect(&s, |_| {}).await.unwrap_err().to_string();
        assert_eq!(
            e,
            "This machine is already connected. Run `quome models disconnect` first."
        );
        assert_eq!(h.opened.borrow().len(), 1, "no second browser trip");
        h.connect(&s, |o| o.replace = true).await.unwrap();
        assert_eq!(h.opened.borrow().len(), 2);
    }

    #[tokio::test]
    async fn bad_flags_are_refused_before_the_browser_opens() {
        let s = MockServer::start().await;
        let h = Harness::new();
        for edit in [
            (|o: &mut ConnectOpts| o.max_concurrency = Some(65)) as fn(&mut ConnectOpts),
            |o| o.url = Some("http://192.168.1.5:8000".into()),
        ] {
            assert!(h.connect(&s, edit).await.is_err());
        }
        assert!(h.opened.borrow().is_empty());
    }

    fn write_profile(home: &Path, expires_at: &str) {
        let mut st = CloudState::default();
        st.profiles.insert(
            "models".into(),
            Profile {
                edition: "cloud".into(),
                api_url: "https://api.example.test".into(),
                console_url: "https://console.example.test".into(),
                issuer: "https://auth.example.test".into(),
                agent_name: "studio".into(),
                agent_principal: "p".into(),
                kid: "k".into(),
                jkt: "j".into(),
                delegation_id: "d".into(),
                expires_at: expires_at.into(),
                org_id: "org-1".into(),
                org_slug: "acme".into(),
                apps_domain: "x".into(),
            },
        );
        st.save_to(home).unwrap();
    }

    #[tokio::test]
    async fn serve_with_a_profile_but_no_key_file_is_not_connected() {
        let h = tempfile::tempdir().unwrap();
        write_profile(h.path(), "2099-01-01T00:00:00Z");
        let store = config::key_store(h.path());
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = serve(
            h.path(),
            &|_| None,
            &store,
            no_commands(),
            Timing::default(),
            None,
            rx,
        )
        .await
        .unwrap();
        assert_eq!(out, Served::NotConnected);
        assert_eq!(serve_exit_code(&out), 0);
    }

    #[tokio::test]
    async fn serve_without_a_connection_says_so_and_exits_0() {
        let h = tempfile::tempdir().unwrap();
        let store = config::key_store(h.path());
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = serve(
            h.path(),
            &|_| None,
            &store,
            no_commands(),
            Timing::default(),
            None,
            rx,
        )
        .await
        .unwrap();
        assert_eq!(out, Served::NotConnected);
        assert_eq!(serve_exit_code(&out), 0);
    }

    #[test]
    fn the_serving_log_line_drops_credentials() {
        assert_eq!(
            loggable_url("http://user:pass@127.0.0.1:11434/base?key=s3cret#x"),
            "http://127.0.0.1:11434/base"
        );
        assert_eq!(
            loggable_url("http://127.0.0.1:11434"),
            "http://127.0.0.1:11434/"
        );
        assert_eq!(loggable_url("::"), "<invalid>");
    }

    #[test]
    fn serve_exit_codes() {
        for (stop, code) in [
            (Stop::Revoked, 0),
            (Stop::MissingCapability, 0),
            (Stop::Shutdown, 0),
            (Stop::Upgraded, 3),
        ] {
            assert_eq!(serve_exit_code(&Served::Stopped(stop)), code, "{stop:?}");
        }
    }

    /// Runs nothing on this computer.
    struct NoCommands;
    impl CommandRunner for NoCommands {
        fn run(&self, _: &str, _: &[String]) -> crate::cloud::clients::runner::RunResult {
            crate::cloud::clients::runner::RunResult::NotFound
        }
    }

    fn no_commands() -> Arc<dyn CommandRunner + Send + Sync> {
        Arc::new(NoCommands)
    }

    /// Nothing listens on a port that was bound and released.
    fn closed_port() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    }

    fn serve_timing() -> Timing {
        Timing {
            backoff_min: Duration::from_millis(10),
            backoff_max: Duration::from_millis(20),
            ..Timing::default()
        }
    }

    #[tokio::test]
    async fn serve_stops_for_good_without_the_capability() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orgs/org-1/models/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(
                serde_json::json!({"detail": "forbidden", "reason": "capability_missing"}),
            ))
            .mount(&s)
            .await;
        let h = Harness::new();
        let local = closed_port();
        h.connect(&s, |o| o.url = Some(local.clone()))
            .await
            .unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            serve(
                h.home.path(),
                &|_| None,
                &h.store(),
                no_commands(),
                serve_timing(),
                None,
                rx,
            ),
        )
        .await
        .expect("serve ends")
        .unwrap();
        assert_eq!(out, Served::Stopped(Stop::MissingCapability));
        assert_eq!(serve_exit_code(&out), 0);
    }

    #[tokio::test]
    async fn serve_dials_the_tunnel_with_the_models_token() {
        let gw = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_url = format!("ws://{}/acme/machine", gw.local_addr().unwrap());
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<Option<String>>();
        tokio::spawn(async move {
            let (tcp, _) = gw.accept().await.unwrap();
            let mut seen = None;
            #[allow(clippy::result_large_err)]
            let cb = |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                seen = req
                    .headers()
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                Ok(resp)
            };
            let ws = tokio_tungstenite::accept_hdr_async(tcp, cb).await.unwrap();
            let _ = seen_tx.send(seen);
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(ws);
        });
        let s = MockServer::start().await;
        mount_platform(&s).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orgs/org-1/models/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "MT-1", "expires_in": 300, "url": gw_url,
            })))
            .mount(&s)
            .await;
        let h = Harness::new();
        let local = closed_port();
        h.connect(&s, |o| o.url = Some(local.clone()))
            .await
            .unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let store = h.store();
        let stopper = async {
            let bearer = seen_rx.await.unwrap();
            tx.send(true).unwrap();
            bearer
        };
        let (out, bearer) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                serve(
                    h.home.path(),
                    &|_| None,
                    &store,
                    no_commands(),
                    serve_timing(),
                    None,
                    rx
                ),
                stopper
            )
        })
        .await
        .expect("the tunnel is dialed and a stop signal ends serve");
        assert_eq!(bearer.as_deref(), Some("Bearer MT-1"));
        let out = out.unwrap();
        assert_eq!(out, Served::Stopped(Stop::Shutdown));
    }

    #[tokio::test]
    async fn status_warns_near_expiry() {
        let h = tempfile::tempdir().unwrap();
        let soon = (chrono::Utc::now() + chrono::Duration::days(3)).to_rfc3339();
        write_profile(h.path(), &soon);
        let store = config::key_store(h.path());
        let (out, code) = status(h.path(), &|_| None, &store, false).await.unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("expires in 3 days"), "{out}");
        assert!(out.contains("quome models connect --replace"), "{out}");

        let far = (chrono::Utc::now() + chrono::Duration::days(60)).to_rfc3339();
        write_profile(h.path(), &far);
        let (out, _) = status(h.path(), &|_| None, &store, false).await.unwrap();
        assert!(!out.contains("expires in"), "{out}");
    }

    #[tokio::test]
    async fn status_json_shapes() {
        let h = Harness::new();
        let (out, code) = status(h.home.path(), &|_| None, &h.store(), true)
            .await
            .unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            serde_json::json!({"connected": false, "api": null, "org": null, "server": null})
        );
        let (text, code) = status(h.home.path(), &|_| None, &h.store(), false)
            .await
            .unwrap();
        assert_eq!(code, 1);
        assert!(text.contains("quome models connect"));

        let s = MockServer::start().await;
        mount_platform(&s).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orgs/org-1/models/machines/me"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({"reason": "no_machine"})),
            )
            .mount(&s)
            .await;
        h.connect(&s, |o| o.server = Some(ServerKind::Quexo))
            .await
            .unwrap();
        let (out, code) = status(h.home.path(), &|_| None, &h.store(), true)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["connected"], true);
        assert_eq!(v["server"], "quexo");
        assert_eq!(v["org"], "acme");
        assert_eq!(v["api"], s.uri());
        assert_eq!(v["remote"], "unknown");
        assert_eq!(v["service_installed"], false);

        // A broken config still gives the required keys.
        let cfg = config::config_path(h.home.path(), &|_| None);
        std::fs::write(&cfg, "not = [valid").unwrap();
        let (out, code) = status(h.home.path(), &|_| None, &h.store(), true)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(code, 0);
        assert!(v["server"].is_null() && v["connected"] == true);
    }

    #[tokio::test]
    async fn disconnect_removes_only_the_machine() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        Mock::given(method("DELETE"))
            .and(path("/api/v1/orgs/org-1/models/machines/me"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&s)
            .await;
        let h = Harness::new();
        seed_default(h.home.path(), &h.store());
        h.connect(&s, |_| {}).await.unwrap();
        let r = disconnect(h.home.path(), &h.store(), &|_| {}, &NoCommands)
            .await
            .unwrap();
        assert!(r.was_connected && r.revoked);
        let st = CloudState::load_from(h.home.path()).unwrap();
        assert!(st.profiles.contains_key("cloud") && !st.profiles.contains_key("models"));
        assert_eq!(st.default, "cloud");
        assert_eq!(h.store().get("cloud").unwrap(), "default-key");
        assert!(!h.home.path().join(".quome/cloud-models.key").exists());
    }

    fn plant_service(home: &Path) {
        let p = if cfg!(target_os = "macos") {
            service::launchd_plist_path(home)
        } else {
            service::systemd_unit_path(home)
        };
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }

    #[tokio::test]
    async fn disconnect_uninstalls_the_service() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        Mock::given(method("DELETE"))
            .and(path("/api/v1/orgs/org-1/models/machines/me"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&s)
            .await;
        let h = Harness::new();
        h.connect(&s, |_| {}).await.unwrap();
        plant_service(h.home.path());
        let run = crate::cloud::clients::runner::fake::Fake::new(|_, _| {
            crate::cloud::clients::runner::fake::ok("501\n")
        });
        disconnect(h.home.path(), &h.store(), &|_| {}, &run)
            .await
            .unwrap();
        assert!(!service::installed(h.home.path()));
        let calls = run.calls();
        assert_eq!(calls[0], "id -u");
        assert!(
            calls[1].contains("cloud.quome.models") || calls[1].contains("quome-models.service")
        );
    }

    #[tokio::test]
    async fn disconnect_reports_a_failed_service_removal_and_continues() {
        let h = Harness::new();
        plant_service(h.home.path());
        let said = RefCell::new(vec![]);
        let r = disconnect(
            h.home.path(),
            &h.store(),
            &|m| said.borrow_mut().push(m.to_string()),
            &NoCommands,
        )
        .await
        .unwrap();
        assert!(!r.was_connected);
        assert!(said
            .borrow()
            .join("\n")
            .contains("Could not remove the background service"));
    }

    #[test]
    fn serve_install_refuses_when_not_connected() {
        let h = tempfile::tempdir().unwrap();
        let run = crate::cloud::clients::runner::fake::Fake::new(|_, _| {
            crate::cloud::clients::runner::fake::ok("501\n")
        });
        let e = install_service(h.path(), &run, Path::new("/x/quome"), &|_| {}).unwrap_err();
        assert!(e.to_string().contains("not connected"), "{e}");
        assert!(run.calls().is_empty());
        assert!(!service::installed(h.path()));
    }

    #[test]
    fn serve_install_when_connected_installs_the_unit() {
        let h = tempfile::tempdir().unwrap();
        write_profile(h.path(), "2099-01-01T00:00:00Z");
        let run = crate::cloud::clients::runner::fake::Fake::new(|_, _| {
            crate::cloud::clients::runner::fake::ok("501\n")
        });
        let said = RefCell::new(vec![]);
        install_service(h.path(), &run, Path::new("/x/quome"), &|m| {
            said.borrow_mut().push(m.to_string())
        })
        .unwrap();
        assert_eq!(run.calls()[0], "id -u");
        let plat = if cfg!(target_os = "macos") {
            service::launchd_plist_path(h.path())
        } else {
            service::systemd_unit_path(h.path())
        };
        assert!(plat.exists());
        if !cfg!(target_os = "macos") {
            assert!(said.borrow().join("\n").contains("loginctl enable-linger"));
        }
    }

    #[test]
    fn serve_uninstall_without_a_service_is_a_note() {
        let h = tempfile::tempdir().unwrap();
        let said = RefCell::new(vec![]);
        uninstall_service(h.path(), &NoCommands, &|m| {
            said.borrow_mut().push(m.to_string())
        })
        .unwrap();
        assert_eq!(said.borrow()[0], "The background service is not installed.");
    }

    #[tokio::test]
    async fn disconnect_survives_a_failed_revoke() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        Mock::given(method("DELETE"))
            .and(path("/api/v1/orgs/org-1/models/machines/me"))
            .respond_with(
                ResponseTemplate::new(500).set_body_json(serde_json::json!({"detail": "boom"})),
            )
            .mount(&s)
            .await;
        let h = Harness::new();
        h.connect(&s, |_| {}).await.unwrap();
        let said = RefCell::new(vec![]);
        let r = disconnect(
            h.home.path(),
            &h.store(),
            &|m| said.borrow_mut().push(m.to_string()),
            &NoCommands,
        )
        .await
        .unwrap();
        assert!(r.was_connected && !r.revoked);
        let said = said.borrow().join("\n");
        assert!(
            said.contains("Could not revoke on the platform:")
                && said.contains("Models › Machines"),
            "{said}"
        );
        assert!(!CloudState::load_from(h.home.path())
            .unwrap()
            .profiles
            .contains_key("models"));
        assert!(!h.home.path().join(".quome/cloud-models.key").exists());
        // Nothing connected: a no-op, not an error.
        let r = disconnect(h.home.path(), &h.store(), &|_| {}, &NoCommands)
            .await
            .unwrap();
        assert!(!r.was_connected);
    }

    #[tokio::test]
    async fn status_reports_the_local_server() {
        let s = MockServer::start().await;
        mount_platform(&s).await;
        let local = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": [{"id": "m1"}, {"id": "m2"}]})),
            )
            .mount(&local)
            .await;
        let h = Harness::new();
        h.connect(&s, |o| {
            o.server = Some(ServerKind::Vllm);
            o.url = Some(local.uri());
        })
        .await
        .unwrap();
        let (out, code) = status(h.home.path(), &|_| None, &h.store(), true)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["local"],
            serde_json::json!({"server": "vllm", "url": local.uri(), "healthy": true,
                "models": ["m1", "m2"], "responses_supported": true})
        );
        let (text, _) = status(h.home.path(), &|_| None, &h.store(), false)
            .await
            .unwrap();
        assert!(text.contains("healthy, 2 models"), "{text}");

        // Nothing listens on a port that was bound and released. (Dropping the mock
        // server does not stop it synchronously, so it cannot stand in for "down".)
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let cfg_path = config::config_path(h.home.path(), &|_| None);
        let mut c = config::load(&cfg_path).unwrap();
        c.url = closed;
        config::save(&cfg_path, &c).unwrap();
        let (out, code) = status(h.home.path(), &|_| None, &h.store(), true)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["local"]["healthy"], false);
    }

    #[tokio::test]
    async fn status_json_survives_an_unreadable_state_file() {
        let h = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(h.path().join(".quome")).unwrap();
        std::fs::write(h.path().join(".quome/cloud.json"), "{not json").unwrap();
        let store = config::key_store(h.path());
        let (out, code) = status(h.path(), &|_| None, &store, true).await.unwrap();
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["connected"], false);
        assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()));
        assert!(status(h.path(), &|_| None, &store, false).await.is_err());
    }

    #[test]
    fn an_expired_approval_reads_plainly() {
        let past = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
        let w = expiry_warning(&past).unwrap();
        assert_eq!(
            w,
            "This machine's approval has expired — run `quome models connect --replace`."
        );
        assert!(!w.contains("before then"));
    }
}
