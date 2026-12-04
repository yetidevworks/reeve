//! Shared server lifecycle operations, used by both the CLI and the TUI so the
//! two never drift. These functions mutate state and (re)render native configs;
//! they do not print — callers format their own feedback.

use crate::backends::{apache_modules, backend_for, server_service_id};
use crate::brew::Brew;
use crate::config::{load_config, save_config};
use crate::daemon::{self, Status};
use crate::php;
use crate::probe::{self, PortState};
use crate::services;
use crate::ssl;
use crate::state::{
    load_state, save_state, ManagedServiceInstance, PhpVersion as Php, Server, ServiceKind, State,
    Vhost, XdebugMode,
};
use anyhow::{anyhow, bail, Context, Result};
use std::path::Path;

/// Fetch a server from state by name, or error.
pub fn require_server(name: &str) -> Result<Server> {
    load_state()?
        .get_server(name)
        .cloned()
        .ok_or_else(|| anyhow!("Server '{name}' not found"))
}

/// The honest, port-aware state of a web server — what launchd *and* the
/// network agree on, so reeve never claims "running" for a server bound to
/// nothing or one whose port a foreign process has stolen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeState {
    /// Not loaded and nothing on its port.
    Stopped,
    /// Our launchd job is bound to its port and serving.
    Serving,
    /// launchd job is loaded but nothing is listening (empty config / bind
    /// failure) — the case that previously showed a misleading "running".
    LoadedNotBound,
    /// A process reeve doesn't manage holds one of the server's ports.
    PortConflict { port: u16, holder: String, pid: u32 },
    /// launchd reports the job crashed.
    Crashed,
}

impl ServeState {
    /// Short status string for the CLI/TUI status column.
    pub fn label(&self) -> String {
        match self {
            ServeState::Stopped => "stopped".to_string(),
            ServeState::Serving => "running".to_string(),
            ServeState::LoadedNotBound => "loaded, not bound".to_string(),
            ServeState::PortConflict { port, holder, .. } => {
                format!(":{port} held by {holder}")
            }
            ServeState::Crashed => "crashed".to_string(),
        }
    }
}

/// The TCP ports a server actually binds: HTTP when it serves a default site or
/// any plain vhost, HTTPS when it serves a default site or any SSL vhost. An
/// all-SSL server binds only HTTPS; an all-plain server binds only HTTP; a
/// server with nothing to serve binds neither.
fn ports_to_bind(server: &Server, state: &crate::state::State) -> Vec<u16> {
    let vhosts = crate::park::effective_vhosts_for(state, &server.name);
    let has_http = server.default_site || vhosts.iter().any(|v| !v.ssl);
    let has_https = server.default_site || vhosts.iter().any(|v| v.ssl);
    let mut ports = Vec::new();
    if has_http {
        ports.push(server.http_port);
    }
    if has_https {
        ports.push(server.https_port);
    }
    ports
}

/// Ports where the server's own job is currently listening (for status detail).
pub fn serving_ports(server: &Server) -> Vec<u16> {
    let our = daemon::pid(&server_service_id(server));
    let state = load_state().unwrap_or_default();
    ports_to_bind(server, &state)
        .into_iter()
        .filter(|&p| probe::classify_port(p, our) == PortState::OursBound)
        .collect()
}

/// Resolve a server's honest, port-aware state (see [`ServeState`]). A server is
/// [`ServeState::Serving`] when its own job is bound to at least one of the
/// ports it should serve — so an HTTP-only or HTTPS-only server is judged on the
/// port it actually binds, not on HTTP alone.
pub fn serve_state(server: &Server) -> ServeState {
    let id = server_service_id(server);
    let our = daemon::pid(&id);
    let state = load_state().unwrap_or_default();
    let ports = ports_to_bind(server, &state);
    // A foreign holder on any port we'd bind is a conflict, whether or not our
    // own job happens to be loaded.
    if let Some((port, pid, holder)) = probe::first_foreign(&ports, our) {
        return ServeState::PortConflict { port, holder, pid };
    }
    // Bound to any port it should serve → Serving.
    if ports
        .iter()
        .any(|&p| probe::classify_port(p, our) == PortState::OursBound)
    {
        return ServeState::Serving;
    }
    match daemon::status(&id) {
        Status::Running => ServeState::LoadedNotBound,
        Status::Error => ServeState::Crashed,
        Status::Stopped => ServeState::Stopped,
    }
}

/// Outcome of starting a server/service: the resulting launchd status, plus an
/// optional note when reeve first had to stop a conflicting `brew services`
/// instance of the same software to free the port.
pub struct Started {
    pub status: Status,
    pub handoff: Option<String>,
}

/// When a port reeve needs is held by a foreign process, and Homebrew is
/// running its own copy of `formula` as a `brew services` job, stop that job so
/// reeve can take over. Returns a note when it stopped one. Best-effort — a
/// manually-launched (non-brew) process is left for the caller to report.
fn reclaim_from_brew(brew: &Brew, formula: &str) -> Option<String> {
    if !brew.service_started(formula) {
        return None;
    }
    brew.stop_service(formula).ok().map(|()| {
        format!("stopped Homebrew's own '{formula}' (brew services) so reeve can manage it")
    })
}

/// Poll briefly for `ports` to come free after stopping a conflicting job — the
/// LISTEN socket usually goes the instant the process dies, but `brew services
/// stop` returns slightly before launchd has fully reaped it.
fn wait_port_release(ports: &[u16], our: Option<u32>) {
    for _ in 0..20 {
        if probe::first_foreign(ports, our).is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Clear the way for a server to bind: if a foreign process holds one of its
/// ports, try to hand off from a `brew services` copy of the same backend;
/// error only if an unmanaged process still holds the port afterward. Returns a
/// note describing any handoff.
fn preflight_ports(server: &Server) -> Result<Option<String>> {
    let id = server_service_id(server);
    let our = daemon::pid(&id);
    let state = load_state().unwrap_or_default();
    let ports = ports_to_bind(server, &state);
    if probe::first_foreign(&ports, our).is_none() {
        return Ok(None);
    }
    let mut note = None;
    if let Ok(brew) = Brew::detect() {
        note = reclaim_from_brew(&brew, backend_for(server.backend).formula());
        if note.is_some() {
            wait_port_release(&ports, our);
        }
    }
    if let Some((port, pid, name)) = probe::first_foreign(&ports, our) {
        bail!(
            "Port {port} is already in use by '{name}' (pid {pid}), which reeve doesn't manage. \
             Stop it (e.g. `brew services stop {name}`) or change this server's port, then retry."
        );
    }
    Ok(note)
}

/// Same handoff as [`preflight_ports`], across every port a managed service
/// binds (mailpit, for one, listens on both SMTP and its web UI).
fn preflight_service(inst: &ManagedServiceInstance) -> Result<Option<String>> {
    let ports = services::ports(inst);
    let our = daemon::pid(&services::service_id(inst.kind));
    if probe::first_foreign(&ports, our).is_none() {
        return Ok(None);
    }
    let mut note = None;
    if let Ok(brew) = Brew::detect() {
        note = reclaim_from_brew(&brew, services::formula(inst.kind));
        if note.is_some() {
            wait_port_release(&ports, our);
        }
    }
    if let Some((port, pid, name)) = probe::first_foreign(&ports, our) {
        bail!(
            "Port {port} is already in use by '{name}' (pid {pid}), which reeve doesn't manage. \
             Stop it (e.g. `brew services stop {name}`), or point {} at another port \
             (`reeve service set {} <port>`), then retry.",
            inst.kind,
            port_hint(inst, port),
        );
    }
    Ok(note)
}

/// `<kind> <key>` for the port that collided, so the error names the exact
/// command that moves it out of the way.
fn port_hint(inst: &ManagedServiceInstance, port: u16) -> String {
    let key = services::port_defs(inst.kind)
        .iter()
        .find(|d| inst.port(d.key, d.default) == port)
        .map(|d| d.key)
        .unwrap_or("port");
    format!("{} {key}", inst.kind)
}

/// Flip a server's enabled flag and persist.
pub fn set_enabled(name: &str, enabled: bool) -> Result<()> {
    let mut state = load_state()?;
    if let Some(s) = state.servers.iter_mut().find(|s| s.name == name) {
        s.enabled = enabled;
    }
    save_state(&state)
}

/// Mint certificates for any SSL vhosts that don't have one yet.
pub fn ensure_vhost_certs(vhosts: &[&Vhost], brew: &Brew) -> Result<()> {
    for v in vhosts {
        if v.ssl && !ssl::exists(&v.server_name) {
            ssl::mint(brew, &v.server_name)?;
        }
    }
    Ok(())
}

/// Render + validate one server's native config from current state. Includes
/// any parked subfolders pointed at this server (Valet-style).
pub fn render_server(server: &Server) -> Result<()> {
    let brew = Brew::detect()?;
    let cfg = load_config()?;
    let state = load_state()?;
    let backend = backend_for(server.backend);
    backend.ensure_installed(&brew)?;
    let vhosts_owned = crate::park::effective_vhosts_for(&state, &server.name);
    let vhosts: Vec<&Vhost> = vhosts_owned.iter().collect();
    ensure_vhost_certs(&vhosts, &brew)?;
    // The default site's HTTPS catch-all needs a `localhost` cert.
    if server.default_site && !ssl::exists(crate::backends::DEFAULT_SITE_HOST) {
        ssl::mint(&brew, crate::backends::DEFAULT_SITE_HOST)?;
    }
    backend.render(server, &vhosts, &state, &cfg, &brew)?;
    backend.validate(server, &brew)?;
    Ok(())
}

/// Render, install the launchd service, and (re)start a server. Marks enabled.
pub fn start_server(name: &str) -> Result<Started> {
    let server = require_server(name)?;
    let handoff = preflight_ports(&server)?;
    render_server(&server)?;
    let brew = Brew::detect()?;
    let backend = backend_for(server.backend);
    let spec = backend.service_spec(&server, &brew)?;
    daemon::install(&spec)?;
    daemon::restart(&server_service_id(&server))?;
    set_enabled(name, true)?;
    Ok(Started {
        status: daemon::status(&server_service_id(&server)),
        handoff,
    })
}

/// Stop a server and mark it disabled.
pub fn stop_server(name: &str) -> Result<()> {
    let server = require_server(name)?;
    daemon::unload(&server_service_id(&server))?;
    set_enabled(name, false)?;
    Ok(())
}

/// Install (or adopt) a PHP version, stand up its FPM master, register it in
/// state, and make it the default if none is set yet. Slow (brew).
pub fn install_php(version: &str) -> Result<()> {
    let brew = Brew::detect()?;
    let record = php::install(&brew, version)?;
    let mut state = load_state()?;
    state.php_versions.retain(|p| p.version != version);
    state.php_versions.push(record);
    state.sort_php();
    save_state(&state)?;
    let mut cfg = load_config()?;
    if cfg.default_php.is_none() {
        cfg.default_php = Some(version.to_string());
        save_config(&cfg)?;
    }
    Ok(())
}

/// Heal a managed version that Homebrew left unpinned (or dropped entirely):
/// install a real `php@<version>` keg and restart its FPM master on the settings
/// it already had. This repairs the keg underneath a version — unlike
/// [`install_php`] it never adds one, so it can't quietly resurrect a version
/// the user removed.
pub fn pin_php(version: &str) -> Result<php::Healed> {
    let brew = Brew::detect()?;
    let state = load_state()?;
    let record = state.get_php(version).cloned().ok_or_else(|| {
        anyhow!("PHP {version} is not managed by reeve — use `reeve php install {version}`")
    })?;
    let healed = php::pin(&brew, &record)?;
    // The same series bump that took the keg also strands the CLI shims if they
    // pointed at this version. The keg is back now, so re-link them.
    if php::cli_shim_dangling() && php::current_cli_php().as_deref() == Some(version) {
        php::set_cli_php(&brew, version)?;
    }
    Ok(healed)
}

/// Stop and unmanage a PHP version. Refuses if a vhost still uses it. Leaves the
/// brew formula installed (so it can be re-adopted); only stops the FPM master
/// and drops it from state.
pub fn remove_php(version: &str) -> Result<()> {
    let mut state = load_state()?;
    let users: Vec<String> = state
        .vhosts
        .iter()
        .filter(|v| v.php_version == version)
        .map(|v| v.server_name.clone())
        .collect();
    if !users.is_empty() {
        bail!("PHP {version} is used by: {}", users.join(", "));
    }
    daemon::uninstall(&php::service_id(version)).ok();
    state.php_versions.retain(|p| p.version != version);
    save_state(&state)?;
    let mut cfg = load_config()?;
    if cfg.default_php.as_deref() == Some(version) {
        cfg.default_php = state.php_versions.first().map(|p| p.version.clone());
        save_config(&cfg)?;
    }
    Ok(())
}

/// Restart a version's FPM master, applying its persisted php.ini / OPcache /
/// pool / Xdebug settings. Falls back to defaults if the version isn't yet in
/// state (e.g. mid-install).
pub fn restart_fpm(version: &str) -> Result<()> {
    let brew = Brew::detect()?;
    let state = load_state()?;
    let record = state.get_php(version).cloned().unwrap_or_else(|| Php {
        version: version.to_string(),
        fpm_socket: php::fpm_socket(version)
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        ..Default::default()
    });
    php::ensure_fpm_running(&brew, &record)
}

/// After the CA's trust changes (`ssl trust` / `untrust`), bring every installed
/// PHP version's CA settings in line and restart the FPM masters whose conf.d
/// changed, so PHP's own HTTPS calls trust local sites exactly when browsers do.
/// Stopped masters are left stopped; they pick the change up when started.
/// Returns the versions whose settings changed.
pub fn sync_php_ca_trust() -> Result<Vec<String>> {
    let brew = Brew::detect()?;
    let state = load_state()?;
    let mut changed = Vec::new();
    for p in &state.php_versions {
        if php::ca::sync(&brew, &p.version)? {
            if daemon::status(&php::service_id(&p.version)) == daemon::Status::Running {
                restart_fpm(&p.version)?;
            }
            changed.push(p.version.clone());
        }
    }
    Ok(changed)
}

/// Stop a version's FPM master (unload its launchd job; leaves it installed and
/// in state, so `apply`/restart brings it back). Note any vhost on this version
/// will 502 until it's restarted.
pub fn stop_fpm(version: &str) -> Result<()> {
    daemon::unload(&php::service_id(version))
}

/// Set one php.ini / OPcache / FPM setting for a version, persist, and restart
/// the FPM master so it takes effect.
pub fn set_php_setting(version: &str, key: &str, value: &str) -> Result<()> {
    if key.starts_with("xdebug.") {
        return configure_xdebug(version, &[(key.to_string(), value.to_string())]).map(|_| ());
    }
    if !php::php_settings_defs().iter().any(|d| d.key == key) {
        bail!("Unknown PHP setting '{key}'. See `reeve php settings {version}`.");
    }
    let mut state = load_state()?;
    let rec = state
        .php_versions
        .iter_mut()
        .find(|p| p.version == version)
        .ok_or_else(|| anyhow!("PHP {version} is not managed"))?;
    rec.settings.insert(key.to_string(), value.to_string());
    let record = rec.clone();
    save_state(&state)?;
    let brew = Brew::detect()?;
    php::ensure_fpm_running(&brew, &record)
}

/// Outcome of changing a server's Apache module selection.
pub struct ModuleChange {
    /// Modules newly loaded as a result, including prerequisites pulled in.
    pub added: Vec<String>,
    /// Modules no longer loaded as a result.
    pub removed: Vec<String>,
    /// Whether the running server was restarted to pick the change up.
    pub restarted: bool,
}

/// Fetch a server and confirm it's an Apache instance — the other backends
/// have no loadable-module concept (nginx modules are compile-time, Caddy needs
/// an `xcaddy` rebuild), so there's nothing to manage for them.
fn require_apache(name: &str) -> Result<Server> {
    let server = require_server(name)?;
    if server.backend != crate::state::Backend::Apache {
        bail!(
            "'{name}' is a {} server — module management is Apache-only.",
            server.backend
        );
    }
    Ok(server)
}

/// Replace a server's Apache module selection, re-render, and restart it when
/// it's running. Rolls the selection back if the new config doesn't pass
/// `httpd -t`, so a bad pick can never leave a server unable to start.
pub fn set_apache_modules(name: &str, modules: Vec<String>) -> Result<ModuleChange> {
    let server = require_apache(name)?;
    let brew = Brew::detect()?;
    // Both snapshots ask for the SSL set so the reported diff is about the
    // user's choice, not about whether this server happens to serve HTTPS —
    // the SSL modules cancel out between the two.
    let before: Vec<String> = apache_modules::load_list(&brew, &server, true)
        .into_iter()
        .map(|(n, _)| n)
        .collect();

    let mut chosen: Vec<String> = modules
        .iter()
        .map(|m| apache_modules::canonical(m))
        .collect();
    chosen.sort();
    chosen.dedup();
    // Prerequisites are re-derived at render time; storing only explicit
    // choices keeps state.toml readable and lets the table evolve.
    chosen.retain(|m| !apache_modules::is_base(m));

    let previous = server.modules.clone();
    let mut state = load_state()?;
    let rec = state
        .servers
        .iter_mut()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow!("Server '{name}' not found"))?;
    rec.modules = chosen;
    let updated = rec.clone();
    save_state(&state)?;

    // Validate against the real httpd. On failure put the old selection back
    // and re-render so the on-disk conf matches state again.
    if let Err(e) = render_server(&updated) {
        let mut state = load_state()?;
        if let Some(rec) = state.servers.iter_mut().find(|s| s.name == name) {
            rec.modules = previous;
        }
        save_state(&state)?;
        let _ = render_server(&require_server(name)?);
        return Err(e.context(format!("module change rejected for '{name}'")));
    }

    let after: Vec<String> = apache_modules::load_list(&brew, &updated, true)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let restarted = matches!(serve_state(&updated), ServeState::Serving);
    if restarted {
        restart_server(name)?;
    }
    Ok(ModuleChange {
        added: after
            .iter()
            .filter(|n| !before.contains(n))
            .cloned()
            .collect(),
        removed: before
            .iter()
            .filter(|n| !after.contains(n))
            .cloned()
            .collect(),
        restarted,
    })
}

/// Enable an Apache module (plus any prerequisites) on a server.
pub fn add_apache_module(name: &str, module: &str) -> Result<ModuleChange> {
    let server = require_apache(name)?;
    let brew = Brew::detect()?;
    let module = apache_modules::resolve_choice(&brew, module)?;
    if server
        .modules
        .iter()
        .any(|m| apache_modules::canonical(m) == module)
    {
        bail!("'{module}' is already enabled on '{name}'");
    }
    let mut modules = server.modules.clone();
    modules.push(module);
    set_apache_modules(name, modules)
}

/// Disable an Apache module on a server. Refuses when another enabled module
/// lists it as a prerequisite, naming the ones that would break.
pub fn remove_apache_module(name: &str, module: &str) -> Result<ModuleChange> {
    let server = require_apache(name)?;
    let module = apache_modules::canonical(module);
    if !server
        .modules
        .iter()
        .any(|m| apache_modules::canonical(m) == module)
    {
        if apache_modules::is_base(&module) {
            bail!("'{module}' is part of reeve's always-on base set and can't be removed.");
        }
        if apache_modules::is_ssl(&module) {
            bail!("'{module}' is loaded automatically whenever '{name}' serves HTTPS.");
        }
        // Loaded, but only because something else needs it — saying "not
        // enabled" about a module plainly present in the conf is just
        // confusing, so name what's actually holding it in.
        let needed_by = apache_modules::dependents_of(&module, &server.modules);
        if !needed_by.is_empty() {
            bail!(
                "'{module}' isn't enabled directly — it's loaded as a prerequisite of {}. \
                 Remove {} instead.",
                needed_by.join(", "),
                if needed_by.len() == 1 {
                    "that"
                } else {
                    "those"
                }
            );
        }
        bail!("'{module}' is not enabled on '{name}'");
    }
    let dependents = apache_modules::dependents_of(&module, &server.modules);
    if !dependents.is_empty() {
        bail!(
            "'{module}' is required by {}. Remove {} first.",
            dependents.join(", "),
            if dependents.len() == 1 { "it" } else { "those" }
        );
    }
    let modules: Vec<String> = server
        .modules
        .iter()
        .filter(|m| apache_modules::canonical(m) != module)
        .cloned()
        .collect();
    set_apache_modules(name, modules)
}

/// Set Xdebug mode for a version, install Xdebug via pecl if enabling and it's
/// missing, persist, and restart the FPM master. Slow when an install is needed.
pub fn set_xdebug(version: &str, mode: XdebugMode) -> Result<()> {
    configure_xdebug(version, &[("xdebug.mode".into(), mode.as_str().into())]).map(|_| ())
}

/// Apply any mix of Xdebug options (`xdebug.mode` included) to a version in
/// one go: validate them all before touching anything, build Xdebug via pecl
/// if the result has it enabled and it isn't loaded, then persist and restart
/// the FPM master. Returns the resulting mode. Slow when an install is needed.
pub fn configure_xdebug(version: &str, changes: &[(String, String)]) -> Result<XdebugMode> {
    let normalized = changes
        .iter()
        .map(|(k, v)| Ok((k.as_str(), php::normalize_xdebug_setting(k, v)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut state = load_state()?;
    let mut record = state
        .get_php(version)
        .cloned()
        .ok_or_else(|| anyhow!("PHP {version} is not managed"))?;
    for (key, value) in &normalized {
        php::apply_xdebug_setting(&mut record, key, value)?;
    }
    // Xdebug fails silently when it can't write its output files, so make sure
    // the directory exists rather than leaving profiles to vanish.
    if let Some(dir) = record.settings.get("xdebug.output_dir") {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create Xdebug output dir {dir}"))?;
    }
    let brew = Brew::detect()?;
    if !record.xdebug.is_off() && !php::extensions::is_loaded(&brew, version, "xdebug")? {
        php::extensions::add(&brew, version, "xdebug")?;
    }
    if let Some(slot) = state.php_versions.iter_mut().find(|p| p.version == version) {
        *slot = record.clone();
    }
    save_state(&state)?;
    php::ensure_fpm_running(&brew, &record)?;
    Ok(record.xdebug)
}

/// Whether enabling Xdebug for a version would need a (slow) pecl build first.
/// An unanswerable check counts as "yes" so callers show the install output.
pub fn xdebug_needs_install(version: &str) -> bool {
    Brew::detect()
        .and_then(|b| php::extensions::is_loaded(&b, version, "xdebug"))
        .map(|loaded| !loaded)
        .unwrap_or(true)
}

/// How many sites (declared and parked, proxies excluded) run on a PHP
/// version. Xdebug is per FPM master, so this is everything a toggle touches.
pub fn sites_on_php(state: &State, version: &str) -> usize {
    state
        .vhosts
        .iter()
        .chain(crate::park::expand_all(state).iter())
        .filter(|v| !v.is_proxy() && v.php_version == version)
        .count()
}

/// Which managed PHP version a CLI Xdebug command acts on, and why.
pub struct XdebugTarget {
    pub version: String,
    /// Human-readable reason, e.g. "grav.test" or "default PHP".
    pub via: String,
}

/// Resolve the PHP version for `reeve xdebug`: an explicit version or site
/// name wins; otherwise the site containing `cwd`; otherwise the default PHP.
pub fn resolve_xdebug_target(target: Option<&str>, cwd: &Path) -> Result<XdebugTarget> {
    let state = load_state()?;
    let sites: Vec<Vhost> = state
        .vhosts
        .iter()
        .cloned()
        .chain(crate::park::expand_all(&state))
        .filter(|v| !v.is_proxy())
        .collect();
    if let Some(t) = target {
        if state.get_php(t).is_some() {
            return Ok(XdebugTarget {
                version: t.to_string(),
                via: format!("PHP {t}"),
            });
        }
        return sites
            .iter()
            .find(|v| v.server_name.eq_ignore_ascii_case(t))
            .map(|v| XdebugTarget {
                version: v.php_version.clone(),
                via: v.server_name.clone(),
            })
            .ok_or_else(|| anyhow!("'{t}' is neither a managed PHP version nor a known site."));
    }
    let here = sites_for_dir(&sites, cwd);
    if let Some(first) = here.first() {
        // Several vhosts can serve one folder on different PHP versions (a
        // php83.test / php84.test pair over the same root) — don't guess.
        if here.iter().any(|v| v.php_version != first.php_version) {
            let names: Vec<String> = here
                .iter()
                .map(|v| format!("{} (PHP {})", v.server_name, v.php_version))
                .collect();
            bail!(
                "This folder is served by several sites on different PHP versions: {}. \
                 Name the version or site to use.",
                names.join(", ")
            );
        }
        return Ok(XdebugTarget {
            version: first.php_version.clone(),
            via: first.server_name.clone(),
        });
    }
    let version = load_config()?
        .default_php
        .filter(|d| state.get_php(d).is_some())
        .or_else(|| state.php_versions.first().map(|p| p.version.clone()))
        .ok_or_else(|| anyhow!("No PHP versions are managed yet."))?;
    Ok(XdebugTarget {
        version,
        via: "default PHP".into(),
    })
}

/// The sites whose project folder contains `dir`. A vhost's `docroot` is its
/// project root (the preset's `public/` is joined only at render time), so a
/// prefix match covers the whole project. When sites nest only the deepest
/// root counts; several sites sharing that root are all returned.
fn sites_for_dir<'a>(sites: &'a [Vhost], dir: &Path) -> Vec<&'a Vhost> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let dir = canon(dir);
    let matches: Vec<(usize, &Vhost)> = sites
        .iter()
        .filter_map(|v| {
            let root = canon(Path::new(&v.docroot));
            dir.starts_with(&root)
                .then(|| (root.components().count(), v))
        })
        .collect();
    let deepest = matches.iter().map(|(d, _)| *d).max().unwrap_or(0);
    matches
        .into_iter()
        .filter(|(d, _)| *d == deepest)
        .map(|(_, v)| v)
        .collect()
}

/// Add a managed service to state (does not start it). Idempotent.
pub fn add_service(kind: ServiceKind) -> Result<()> {
    let mut state = load_state()?;
    if state.get_service(kind).is_none() {
        state.services.push(ManagedServiceInstance::new(kind));
        save_state(&state)?;
    }
    Ok(())
}

/// What a [`set_service_ports`] call actually did, so callers can say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortChange {
    /// The service was running, so it was restarted onto the new port.
    Restarted,
    /// The service is stopped; it binds the new port on its next start.
    OnNextStart,
    /// The ports were already what was asked for.
    Unchanged,
}

/// Set one of a service's listening ports (see [`set_service_ports`]).
pub fn set_service_port(
    kind: ServiceKind,
    key: &str,
    port: u16,
) -> Result<(ManagedServiceInstance, PortChange)> {
    set_service_ports(kind, &[(key, port)])
}

/// Re-point a service's listening ports, persist them, and restart the service
/// if it's currently running so the change takes effect immediately. Returns
/// the saved instance plus whether it was restarted. Registers the service in
/// state first if it isn't there yet, so a port can be set before a first start.
pub fn set_service_ports(
    kind: ServiceKind,
    ports: &[(&str, u16)],
) -> Result<(ManagedServiceInstance, PortChange)> {
    let mut state = load_state()?;
    let mut inst = state
        .get_service(kind)
        .cloned()
        .unwrap_or_else(|| ManagedServiceInstance::new(kind));
    for (key, port) in ports {
        services::check_port_key(kind, key)?;
        if *port == 0 {
            bail!("Port must be between 1 and 65535");
        }
        match services::default_port(kind, key) {
            // Store only non-default ports, so state.toml stays minimal and a
            // service nobody re-pointed keeps tracking the formula's default.
            Some(d) if d == *port => inst.ports.remove(*key),
            _ => inst.ports.insert(key.to_string(), *port),
        };
    }
    check_service_ports_free(&state, &inst)?;

    let changed = match state.get_service(kind) {
        Some(existing) => existing.ports != inst.ports,
        None => true,
    };
    // Refuse a port some other process already holds *before* saving, so a
    // rejected change never leaves state claiming a port nothing can bind.
    // Only newly-taken ports are probed: one the service already binds itself
    // would read as in-use every time.
    let held = state
        .get_service(kind)
        .map(services::ports)
        .unwrap_or_default();
    let moved: Vec<u16> = services::ports(&inst)
        .into_iter()
        .filter(|p| !held.contains(p))
        .collect();
    let our = daemon::pid(&services::service_id(kind));
    if let Some((port, pid, name)) = probe::first_foreign(&moved, our) {
        bail!(
            "Port {port} is already in use by '{name}' (pid {pid}). \
             Pick another port, or stop that process first."
        );
    }
    match state.services.iter_mut().find(|s| s.kind == kind) {
        Some(s) => s.ports = inst.ports.clone(),
        None => state.services.push(inst.clone()),
    }
    save_state(&state)?;

    // A stopped service just picks the ports up on its next start; a running
    // one has them baked into its launchd job, so it needs restarting.
    let running = matches!(
        daemon::status(&services::service_id(kind)),
        Status::Running | Status::Error
    );
    let outcome = match (changed, running) {
        (false, _) => PortChange::Unchanged,
        (true, false) => PortChange::OnNextStart,
        (true, true) => {
            restart_service(kind)?;
            PortChange::Restarted
        }
    };
    Ok((inst, outcome))
}

/// Reject a port another managed service or web server already claims, or that
/// the service would bind twice — collisions otherwise only appear later as a
/// crash-looping launchd job.
fn check_service_ports_free(state: &State, inst: &ManagedServiceInstance) -> Result<()> {
    let mine = services::ports(inst);
    for (i, port) in mine.iter().enumerate() {
        if mine[..i].contains(port) {
            bail!("Port {port} is used twice by {}", inst.kind);
        }
        for other in state.services.iter().filter(|s| s.kind != inst.kind) {
            if services::ports(other).contains(port) {
                bail!("Port {port} is already used by service '{}'", other.kind);
            }
        }
        if let Some(srv) = state
            .servers
            .iter()
            .find(|s| s.http_port == *port || s.https_port == *port)
        {
            bail!("Port {port} is already used by server '{}'", srv.name);
        }
    }
    Ok(())
}

/// Ensure a service is installed, stand up its launchd master, and mark it
/// enabled. Registers it in state first if absent. Slow when a brew install
/// is needed.
pub fn start_service(kind: ServiceKind) -> Result<Started> {
    let brew = Brew::detect()?;
    services::ensure_installed(&brew, kind)?;
    let mut state = load_state()?;
    match state.services.iter_mut().find(|s| s.kind == kind) {
        Some(s) => s.enabled = true,
        None => {
            let mut inst = ManagedServiceInstance::new(kind);
            inst.enabled = true;
            state.services.push(inst);
        }
    }
    let inst = state
        .get_service(kind)
        .cloned()
        .expect("just ensured present");
    // A leftover `brew services` copy (e.g. `brew services start redis`) would
    // hold the port and make reeve's foreground master crash-loop; hand off.
    let handoff = preflight_service(&inst)?;
    let spec = services::service_spec(&brew, &inst)?;
    daemon::install(&spec)?;
    daemon::restart(&services::service_id(kind))?;
    save_state(&state)?;
    Ok(Started {
        status: daemon::status(&services::service_id(kind)),
        handoff,
    })
}

/// Stop a service's launchd master and mark it disabled.
pub fn stop_service(kind: ServiceKind) -> Result<()> {
    daemon::unload(&services::service_id(kind))?;
    let mut state = load_state()?;
    if let Some(s) = state.services.iter_mut().find(|s| s.kind == kind) {
        s.enabled = false;
    }
    save_state(&state)
}

/// Restart a service's launchd master (re-installs the spec first).
pub fn restart_service(kind: ServiceKind) -> Result<Status> {
    let brew = Brew::detect()?;
    let state = load_state()?;
    let inst = state
        .get_service(kind)
        .cloned()
        .unwrap_or_else(|| ManagedServiceInstance::new(kind));
    preflight_service(&inst)?;
    let spec = services::service_spec(&brew, &inst)?;
    daemon::install(&spec)?;
    daemon::restart(&services::service_id(kind))?;
    Ok(daemon::status(&services::service_id(kind)))
}

/// Stop a service and drop it from state. Leaves the brew formula installed.
pub fn remove_service(kind: ServiceKind) -> Result<()> {
    daemon::uninstall(&services::service_id(kind)).ok();
    let mut state = load_state()?;
    state.services.retain(|s| s.kind != kind);
    save_state(&state)
}

/// Park a directory (validates server + PHP + dir), replacing any existing park
/// for the same root. Returns the number of sites it currently expands to.
pub fn add_park(root: &str, server: &str, php: &str, tld: &str, ssl: bool) -> Result<usize> {
    if !std::path::Path::new(root).is_dir() {
        bail!("'{root}' is not a directory");
    }
    let mut state = load_state()?;
    if state.get_server(server).is_none() {
        bail!("Server '{server}' does not exist");
    }
    if state.get_php(php).is_none() {
        bail!("PHP {php} is not installed. Run `reeve php install {php}`.");
    }
    let park = crate::state::Park {
        root: root.to_string(),
        server: server.to_string(),
        php_version: php.to_string(),
        tld: tld.to_string(),
        ssl,
    };
    let n = crate::park::expand(&park).len();
    state.parks.retain(|p| p.root != root);
    state.parks.push(park);
    save_state(&state)?;
    Ok(n)
}

/// Parked hosts that exist on disk but aren't in any generated config yet.
///
/// Parked folders are expanded from the filesystem at render time, so a folder
/// created since the last `apply` shows up in the dashboard (which reads the
/// directory live) while nothing is actually serving it. On a server with a
/// catch-all default site that's especially misleading: the host answers with
/// the sites root instead of failing, so it looks served.
///
/// Every backend writes each host's name into its config verbatim — Apache's
/// `ServerName`, nginx's `server_name`, Caddy's site address — so searching the
/// generated files for the name is an accurate, backend-agnostic test without
/// having to parse any of them.
pub fn unapplied_parked_hosts(state: &crate::state::State) -> Vec<String> {
    let parked = crate::park::expand_all(state);
    if parked.is_empty() {
        return Vec::new();
    }
    let Ok(dir) = crate::paths::generated_dir() else {
        return Vec::new();
    };
    let mut rendered = String::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                rendered.push_str(&text);
            }
        }
    }
    // Nothing rendered at all means nothing has been applied; saying every
    // parked site is unapplied is accurate but useless noise on a fresh setup.
    if rendered.is_empty() {
        return Vec::new();
    }
    parked
        .into_iter()
        .map(|v| v.server_name)
        .filter(|host| !rendered.contains(host.as_str()))
        .collect()
}

/// Stop parking a directory. Errors if it wasn't parked.
pub fn remove_park(root: &str) -> Result<()> {
    let mut state = load_state()?;
    let before = state.parks.len();
    state.parks.retain(|p| p.root != root);
    if state.parks.len() == before {
        bail!("'{root}' is not parked");
    }
    save_state(&state)
}

/// Set the default PHP version. This governs both new vhosts *and* every
/// server's catch-all default site (e.g. `localhost` serving the sites root).
/// The default site's FPM socket is baked into each server's generated config,
/// so a plain config change doesn't reach a running server — it keeps proxying
/// to the old version until restarted. To make the switch take effect right
/// away, any *running* server that serves a default site is re-rendered and
/// restarted here. Returns the names of the servers that were restarted so the
/// caller can report them.
pub fn set_default_php(version: &str) -> Result<Vec<String>> {
    let mut cfg = load_config()?;
    cfg.default_php = Some(version.to_string());
    save_config(&cfg)?;

    // Only default-site servers embed the default PHP socket, and we only touch
    // ones already running — restarting a stopped server would silently start it.
    let state = load_state()?;
    let mut restarted = Vec::new();
    for server in state.servers.iter().filter(|s| s.default_site) {
        if serve_state(server) == ServeState::Serving {
            restart_server(&server.name)?;
            restarted.push(server.name.clone());
        }
    }
    Ok(restarted)
}

/// Point the CLI `php` shim (`~/.reeve/bin`) at a version, making it the default
/// terminal `php`. Returns whether the shim currently wins on `PATH` — when it
/// doesn't, the switch won't take effect until the user adds `~/.reeve/bin`
/// ahead of Homebrew's bin (the CLI's `reeve php cli` offers to wire that up).
pub fn set_cli_php(version: &str) -> Result<bool> {
    let brew = Brew::detect()?;
    php::set_cli_php(&brew, version)?;
    Ok(php::shim_on_path(&brew))
}

/// Re-render and restart a running server (picks up config changes).
pub fn restart_server(name: &str) -> Result<Status> {
    let server = require_server(name)?;
    // Reclaim the port from a brew-services copy if one is squatting on it; the
    // handoff note isn't surfaced on restart (start is the primary path).
    preflight_ports(&server)?;
    render_server(&server)?;
    let brew = Brew::detect()?;
    let backend = backend_for(server.backend);
    let spec = backend.service_spec(&server, &brew)?;
    daemon::install(&spec)?;
    daemon::restart(&server_service_id(&server))?;
    Ok(daemon::status(&server_service_id(&server)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Backend, State};

    fn server(name: &str, default_site: bool) -> Server {
        Server {
            name: name.into(),
            backend: Backend::Caddy,
            http_port: 80,
            https_port: 443,
            enabled: true,
            default_site,
            default_preset: Default::default(),
            default_root: None,
            settings: Default::default(),
            modules: Vec::new(),
        }
    }

    fn vhost(server: &str, ssl: bool) -> Vhost {
        Vhost {
            server_name: format!("{}-site.test", if ssl { "s" } else { "p" }),
            server: server.into(),
            docroot: "/tmp".into(),
            php_version: "8.4".into(),
            ssl,
            preset: Default::default(),
            proxy_target: None,
        }
    }

    #[test]
    fn ports_to_bind_follows_http_https_mix() {
        let mut state = State::default();
        let s = server("caddy", false);

        // No vhosts, no default site → binds nothing.
        assert_eq!(ports_to_bind(&s, &state), Vec::<u16>::new());

        // Plain vhost only → HTTP only.
        state.vhosts.push(vhost("caddy", false));
        assert_eq!(ports_to_bind(&s, &state), vec![80]);

        // Add an SSL vhost → both.
        state.vhosts.push(vhost("caddy", true));
        assert_eq!(ports_to_bind(&s, &state), vec![80, 443]);

        // SSL vhost only → HTTPS only.
        let mut https_only = State::default();
        https_only.vhosts.push(vhost("caddy", true));
        assert_eq!(ports_to_bind(&s, &https_only), vec![443]);

        // Default site forces both regardless of vhosts.
        let ds = server("caddy", true);
        assert_eq!(ports_to_bind(&ds, &State::default()), vec![80, 443]);
    }

    #[test]
    fn serve_state_labels() {
        assert_eq!(ServeState::Serving.label(), "running");
        assert_eq!(ServeState::Stopped.label(), "stopped");
        assert_eq!(ServeState::LoadedNotBound.label(), "loaded, not bound");
        assert_eq!(ServeState::Crashed.label(), "crashed");
        assert_eq!(
            ServeState::PortConflict {
                port: 80,
                holder: "httpd".into(),
                pid: 42,
            }
            .label(),
            ":80 held by httpd"
        );
    }

    fn site(name: &str, docroot: &str) -> Vhost {
        Vhost {
            server_name: name.into(),
            server: "apache".into(),
            docroot: docroot.into(),
            php_version: "8.3".into(),
            ssl: false,
            preset: Default::default(),
            proxy_target: None,
        }
    }

    #[test]
    fn sites_for_dir_matches_the_deepest_project_root() {
        let sites = vec![
            site("outer.test", "/nonexistent/ws/outer"),
            site("inner.test", "/nonexistent/ws/outer/nested"),
            site("other.test", "/nonexistent/ws/other"),
            site("twin.test", "/nonexistent/ws/other"),
        ];
        let hit = |d: &str| -> Vec<&str> {
            sites_for_dir(&sites, Path::new(d))
                .iter()
                .map(|v| v.server_name.as_str())
                .collect()
        };
        assert_eq!(hit("/nonexistent/ws/outer"), ["outer.test"]);
        assert_eq!(hit("/nonexistent/ws/outer/src/lib"), ["outer.test"]);
        assert_eq!(hit("/nonexistent/ws/outer/nested/public"), ["inner.test"]);
        // Two sites over one root are both reported for the caller to judge.
        assert_eq!(
            hit("/nonexistent/ws/other/app"),
            ["other.test", "twin.test"]
        );
        // A shared parent holding many sites is not itself a site, and a name
        // that merely shares a prefix doesn't count as inside.
        assert!(hit("/nonexistent/ws").is_empty());
        assert!(hit("/nonexistent/ws/outer-two").is_empty());
    }
}
