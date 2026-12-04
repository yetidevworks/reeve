//! ratatui dashboard — stacked Servers / PHP / Vhosts panels with live status
//! and action keys. Shares all lifecycle logic with the CLI via `crate::ops`.

mod pathpick;
mod traffic;
mod ui;

use crate::backends::settings_defs;
use crate::brew::Brew;
use crate::config::{load_config, save_config, Config};
use crate::daemon::{self, Status};
use crate::doctor::{self, Health};
use crate::logs;
use crate::ops;
use crate::php;
use crate::ssl;
use crate::state::{load_state, Backend, Framework, ServiceKind, State, XdebugMode};
use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, layout::Rect, Terminal};
use std::cell::RefCell;
use std::io::{self, Stdout, Write as _};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Servers,
    Php,
    Vhosts,
    /// Read-only list of sites expanded from parked directories.
    Parked,
    Services,
}

/// A panel's on-screen geometry from the last render, used to map mouse clicks
/// and wheel events back to a panel + row. `offset` is the first visible row
/// index (panels scroll to keep their selection in view), `len` the row count.
#[derive(Clone, Copy)]
pub struct PanelHit {
    pub panel: Panel,
    pub rect: Rect,
    pub offset: usize,
    pub len: usize,
}

/// A clickable URL region recorded during render. After each `terminal.draw`,
/// `run_loop` re-stamps these cells with OSC 8 hyperlink escapes so capable
/// terminals (iTerm2, Ghostty, WezTerm, Kitty, …) make them click-to-open.
/// ratatui's cell buffer can't carry OSC 8, so we inject it post-draw.
pub struct HyperLink {
    /// Top-left cell of the link text (absolute terminal coordinates).
    pub x: u16,
    pub y: u16,
    /// The visible link text (already clamped to fit the panel width).
    pub text: String,
    /// The URL to open (same as `text` here, kept separate for clarity).
    pub url: String,
    /// Row styling to reproduce so the stamp matches what ratatui drew.
    pub reversed: bool,
    pub bold: bool,
}

pub struct App {
    pub config: Config,
    pub state: State,
    pub focus: Panel,
    pub sel_server: usize,
    pub sel_php: usize,
    pub sel_vhost: usize,
    /// Vhost list sort: column 0=host 1=server 2=php 3=path, and ascending flag.
    pub vhost_sort_col: usize,
    pub vhost_sort_asc: bool,
    pub sel_service: usize,
    /// Selection in the Parked panel (read-only; used for scrolling/inspection).
    pub sel_parked: usize,
    /// Panel rects from the last render, for mouse hit-testing. Interior
    /// mutability because `ui::render` takes `&App`.
    pub hit_rects: RefCell<Vec<PanelHit>>,
    /// Clickable URL regions from the last render, stamped as OSC 8 hyperlinks
    /// after each draw. Interior mutability because `ui::render` takes `&App`.
    pub links: RefCell<Vec<HyperLink>>,
    /// Secret screenshot helper: when on, displayed paths have the real home
    /// dir rewritten to `/Users/andy` so they don't leak the username. Toggled
    /// with `~` (deliberately absent from the key bar).
    pub anonymize: bool,
    /// The real home path to rewrite when anonymizing (e.g. `/Users/rhuk`).
    pub anon_home: Option<String>,
    pub server_status: Vec<crate::ops::ServeState>,
    pub php_status: Vec<Status>,
    pub service_status: Vec<Status>,
    /// Parked hosts that exist on disk but aren't in any generated config yet —
    /// folders added since the last apply. Shown in the Parked panel title so
    /// the dashboard doesn't list sites that nothing is actually serving.
    pub parked_unapplied: usize,
    /// Parked-directory sites expanded from `state.parks` (read-only, derived).
    pub parked_vhosts: Vec<crate::state::Vhost>,
    pub message: String,
    pub wizard: Option<VhostWizard>,
    /// When set, a "remove vhost <name>?" confirmation is showing.
    pub confirm_remove: Option<String>,
    /// Server-edit modal (ports/backend), when open.
    pub server_wizard: Option<ServerWizard>,
    /// Per-backend settings modal, when open.
    pub settings_modal: Option<SettingsModal>,
    /// PHP-install input modal, when open.
    pub php_install: Option<PhpInstallModal>,
    /// When set, a "remove PHP <version>?" confirmation is showing.
    pub confirm_remove_php: Option<String>,
    /// A PHP version queued for install — run_loop suspends the TUI, installs
    /// it (showing brew output), then resumes. Avoids a frozen screen.
    pub pending_install: Option<String>,
    /// Managed versions Homebrew can no longer provide any keg for, each with a
    /// ready-made explanation. Recomputed every refresh; drives the PHP panel's
    /// warning and the `H` heal key.
    pub php_needs_repair: Vec<(String, String)>,
    /// Managed versions running off Homebrew's unversioned `php` keg, paired
    /// with its exact version (e.g. "8.5.10"). Informational, not a fault:
    /// while a series is the current stable one that keg is the only thing that
    /// provides it. They land in `php_needs_repair` if it ever moves on.
    pub php_floating: Vec<(String, String)>,
    /// A queued pin — run_loop suspends the TUI to show the (slow) brew output.
    pub pending_pin: Option<String>,
    /// Whether `*.tld` system resolution is configured (host resolver present).
    pub dns_ok: bool,
    /// "remove server <name>?" confirmation, when showing.
    pub confirm_remove_server: Option<String>,
    /// PHP extensions manager modal, when open.
    pub ext_modal: Option<ExtModal>,
    /// A queued (slow) pecl add/remove — run_loop suspends the TUI to show output.
    pub pending_ext: Option<PendingExt>,
    /// Global preferences (local TLD, sites root, default backend) modal.
    pub config_modal: Option<ConfigModal>,
    /// Per-version PHP settings modal (php.ini / OPcache / FPM pool), when open.
    pub php_settings: Option<PhpSettingsModal>,
    pub xdebug_modal: Option<XdebugModal>,
    /// Apache module picker for the selected server, when open.
    pub modules_modal: Option<ModulesModal>,
    /// A queued Xdebug change (version + option changes, `xdebug.mode`
    /// included) that needs a (slow) pecl install — run_loop
    /// suspends the TUI to show output, like `pending_ext`.
    pub pending_xdebug: Option<(String, Vec<(String, String)>)>,
    /// Service-picker modal (choose a kind to add), when open.
    pub service_picker: Option<ServicePicker>,
    /// Per-service port modal (e.g. mailpit's SMTP/web-UI ports), when open.
    pub service_ports: Option<ServicePortsModal>,
    /// Park manager modal, when open.
    pub park_modal: Option<ParkModal>,
    /// A queued service start that may need a (slow) brew install — run_loop
    /// suspends the TUI to show output.
    pub pending_service: Option<crate::state::ServiceKind>,
    /// A queued server start whose backend needs a (slow) brew install.
    pub pending_server: Option<String>,
    /// A queued DNS setup. When escalation needs an interactive terminal `sudo`
    /// (no GUI admin dialog — e.g. over SSH, or on Linux), run_loop suspends the
    /// dashboard so the password prompt is visible, then resumes.
    pub pending_dns: bool,
    /// Log-viewer modal (read-only tail of a service log), when open.
    pub log_modal: Option<LogModal>,
    /// Full doctor report modal, when open.
    pub doctor_modal: Option<DoctorModal>,
    /// Live traffic collector (tailer threads + event buffer). Created the
    /// first time the traffic view opens, then kept for the whole session so
    /// reopening the view keeps its history.
    pub traffic: Option<crate::traffic::Monitor>,
    /// Whether the full-screen traffic view is showing.
    pub traffic_view: bool,
    /// Index into the traffic filter cycle (all / per-server / per-vhost).
    pub traffic_filter_idx: usize,
    /// Text query narrowing the traffic view (set with `/`; matches host,
    /// path, and server name).
    pub traffic_search: String,
    /// Whether the traffic view's `/` search input is capturing keystrokes.
    pub traffic_search_input: bool,
    /// Worst-of health across all diagnostics, shown in the title bar.
    pub health: Health,
    /// Set after an action that may have disturbed the terminal (e.g. the admin
    /// dialog); run_loop does a full repaint to clear any leftover artifacts.
    force_clear: bool,
    should_quit: bool,
}

/// Read-only log viewer for a single service's log file.
pub struct LogModal {
    pub label: String,
    pub lines: Vec<String>,
    /// First visible line index (scroll offset).
    pub scroll: usize,
}

/// Full `doctor` report as a modal (each line health-colored).
pub struct DoctorModal {
    pub lines: Vec<(Health, String)>,
}

/// Trailing lines to load into the log viewer.
pub const LOG_TAIL_LINES: usize = 500;

/// Global preferences modal. Edits `config.toml` (local TLD, sites root,
/// default backend) — distinct from per-server [`SettingsModal`].
pub struct ConfigModal {
    pub tld: String,
    pub sites_root: String,
    pub backend_idx: usize,
    /// 0 = TLD, 1 = sites root, 2 = default backend.
    pub field: usize,
    pub error: Option<String>,
    /// TLD as saved on open, so we can warn when it changes (DNS needs re-setup).
    pub orig_tld: String,
}

/// Editable fields in the global config modal.
pub const CONFIG_FIELDS: usize = 3;

/// Modal to type a PHP version to install.
pub struct PhpInstallModal {
    pub version: String,
    pub error: Option<String>,
}

/// PHP extensions manager modal for one version.
pub struct ExtModal {
    pub version: String,
    /// Currently-loaded extensions (`php -m`), sorted.
    pub loaded: Vec<String>,
    /// Text being typed to add a new extension.
    pub input: String,
    /// Highlighted entry in `loaded` (used when `input` is empty).
    pub sel: usize,
    pub error: Option<String>,
}

/// A queued pecl operation, run outside the alternate screen (it's slow).
pub enum ExtAction {
    Add(String),
    Remove(String),
}
pub struct PendingExt {
    pub version: String,
    pub action: ExtAction,
}

/// Per-backend settings modal state. `values` parallels
/// `backends::settings_defs(backend)`.
pub struct SettingsModal {
    pub server_name: String,
    pub backend: Backend,
    pub values: Vec<String>,
    pub field: usize,
    pub error: Option<String>,
}

/// One row of the Apache module picker.
pub struct ModuleRow {
    pub name: String,
    /// Chosen explicitly on this server.
    pub enabled: bool,
    /// Pulled in as another choice's prerequisite rather than picked directly.
    pub implied: bool,
    /// Part of reeve's always-on base set (or the auto-on SSL pair), so it
    /// can't be toggled.
    pub locked: bool,
}

/// Apache module picker for one server: the whole shipped catalog, filterable,
/// with space toggling a row. Apache-only — the other backends compile their
/// modules in.
pub struct ModulesModal {
    pub server_name: String,
    /// Full catalog, alphabetical. `mpm_*` is excluded upstream.
    pub rows: Vec<ModuleRow>,
    /// Typed text narrowing the list.
    pub filter: String,
    /// Index into the *filtered* view, not into `rows`.
    pub sel: usize,
    pub error: Option<String>,
    /// Set while the (re)render + restart runs, so the modal can say so.
    pub busy: bool,
}

impl ModulesModal {
    /// Indices into `rows` matching the current filter.
    pub fn visible(&self) -> Vec<usize> {
        let f = self.filter.trim().to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, r)| f.is_empty() || r.name.contains(&f))
            .map(|(i, _)| i)
            .collect()
    }

    /// Modules explicitly chosen — what gets persisted.
    pub fn chosen(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| r.enabled && !r.locked)
            .map(|r| r.name.clone())
            .collect()
    }

    /// Recompute which rows are only on because something else needs them.
    pub fn recompute_implied(&mut self) {
        let effective = crate::backends::apache_modules::with_prereqs(&self.chosen());
        for r in self.rows.iter_mut() {
            r.implied = !r.enabled && !r.locked && effective.contains(&r.name);
        }
    }
}

/// Service-picker modal: choose a service kind to add + start. `sel` indexes
/// `ServiceKind::all()`.
pub struct ServicePicker {
    pub sel: usize,
}

/// Per-service port modal. `values` parallels `services::port_defs(kind)` —
/// one text field per configurable port (mailpit has SMTP + web UI, the
/// databases just one).
pub struct ServicePortsModal {
    pub kind: ServiceKind,
    pub values: Vec<String>,
    pub field: usize,
    pub error: Option<String>,
}

/// Editable fields in the park manager (parks list, dir, server, php, ssl).
pub const PARK_FIELDS: usize = 5;

/// Park manager modal: lists existing parks (removable) and an add form.
pub struct ParkModal {
    pub dir: String,
    pub server_idx: usize,
    pub php_idx: usize,
    pub ssl: bool,
    /// Highlighted existing park (field 0), for removal.
    pub sel_park: usize,
    /// 0 = parks list, 1 = dir, 2 = server, 3 = php, 4 = ssl.
    pub field: usize,
    pub error: Option<String>,
}

/// Per-version PHP settings modal state. `values` parallels
/// `php::php_settings_defs()`.
pub struct PhpSettingsModal {
    pub version: String,
    pub values: Vec<String>,
    pub field: usize,
    pub error: Option<String>,
}

/// Per-version Xdebug options modal state. `values` parallels
/// `php::xdebug_settings_defs()`; fields with `choices` cycle instead of
/// taking typed text.
pub struct XdebugModal {
    pub version: String,
    pub values: Vec<String>,
    pub field: usize,
    pub error: Option<String>,
}

/// Backends in selector order.
pub const BACKENDS: [Backend; 4] = [
    Backend::Caddy,
    Backend::Apache,
    Backend::Nginx,
    Backend::Ols,
];
/// Editable fields in the server modal (Backend, HTTP, HTTPS, Default site).
pub const SERVER_FIELDS: usize = 6;

/// Modal form state for editing a server's ports/backend.
pub struct ServerWizard {
    pub backend_idx: usize,
    pub http: String,
    pub https: String,
    /// Serve a catch-all default site on the HTTP port.
    pub default_site: bool,
    /// Index into `Framework::all()` for the default site's preset.
    pub preset_idx: usize,
    /// Docroot for the default site; empty = fall back to the global sites root.
    pub default_root: String,
    pub field: usize,
    pub error: Option<String>,
    /// `Some(orig)` when editing an existing server; `None` when creating one.
    pub editing: Option<String>,
    /// Whether each backend (parallel to `BACKENDS`) has its brew formula present.
    pub installed: [bool; 4],
}

/// Number of editable fields in the new-vhost wizard
/// (host, docroot, php, server, ssl, preset, proxy).
pub const WIZARD_FIELDS: usize = 7;

/// The Proxy-target field index in the wizard.
const FIELD_PROXY: usize = 6;

/// Modal form state for creating a vhost.
pub struct VhostWizard {
    pub server_name: String,
    pub docroot: String,
    pub php_idx: usize,
    pub server_idx: usize,
    pub ssl: bool,
    pub field: usize,
    pub error: Option<String>,
    /// `Some(original_host)` when editing an existing vhost; `None` when creating.
    pub editing: Option<String>,
    /// Whether the Doc root autocomplete dropdown is open (captures ↑/↓).
    pub dropdown_open: bool,
    /// Highlighted entry within the open dropdown.
    pub path_sel: Option<usize>,
    /// Framework preset (field 5).
    pub preset: Framework,
    /// Reverse-proxy upstream URL (field 6). Empty = a normal PHP/file vhost.
    pub proxy: String,
}

impl VhostWizard {
    /// Live filesystem suggestions for the current `docroot` text (capped).
    pub fn path_suggestions(&self) -> Vec<pathpick::PathEntry> {
        pathpick::read_dir_filtered(&self.docroot, PATH_SUGGESTION_CAP)
    }

    /// True when the dropdown should capture ↑/↓ (Doc root field + open).
    fn dropdown_active(&self) -> bool {
        self.field == FIELD_DOCROOT && self.dropdown_open
    }

    /// Move to a field; landing on Doc root (re)opens its dropdown.
    fn goto_field(&mut self, field: usize) {
        self.field = field;
        self.path_sel = None;
        if field == FIELD_DOCROOT {
            self.dropdown_open = true;
        }
    }

    fn next_field(&mut self) {
        self.goto_field((self.field + 1) % WIZARD_FIELDS);
    }

    fn prev_field(&mut self) {
        self.goto_field((self.field + WIZARD_FIELDS - 1) % WIZARD_FIELDS);
    }
}

/// Max entries shown in the Doc root dropdown.
pub const PATH_SUGGESTION_CAP: usize = 8;

impl App {
    fn load() -> Result<Self> {
        let mut app = App {
            config: load_config().unwrap_or_default(),
            state: State::default(),
            focus: Panel::Servers,
            sel_server: 0,
            sel_php: 0,
            sel_vhost: 0,
            vhost_sort_col: 0,
            vhost_sort_asc: true,
            sel_service: 0,
            sel_parked: 0,
            hit_rects: RefCell::new(Vec::new()),
            links: RefCell::new(Vec::new()),
            anonymize: false,
            anon_home: std::env::var("HOME").ok().filter(|h| !h.is_empty()),
            server_status: Vec::new(),
            php_status: Vec::new(),
            service_status: Vec::new(),
            parked_vhosts: Vec::new(),
            message: "ready".into(),
            wizard: None,
            confirm_remove: None,
            server_wizard: None,
            settings_modal: None,
            php_install: None,
            confirm_remove_php: None,
            pending_install: None,
            php_needs_repair: Vec::new(),
            php_floating: Vec::new(),
            pending_pin: None,
            dns_ok: false,
            confirm_remove_server: None,
            ext_modal: None,
            modules_modal: None,
            pending_ext: None,
            config_modal: None,
            php_settings: None,
            xdebug_modal: None,
            pending_xdebug: None,
            service_picker: None,
            service_ports: None,
            parked_unapplied: 0,
            park_modal: None,
            pending_service: None,
            pending_server: None,
            pending_dns: false,
            log_modal: None,
            doctor_modal: None,
            traffic: None,
            traffic_view: false,
            traffic_filter_idx: 0,
            traffic_search: String::new(),
            traffic_search_input: false,
            health: Health::Ok,
            force_clear: false,
            should_quit: false,
        };
        app.refresh();
        Ok(app)
    }

    /// Reload state from disk and recompute live launchd statuses.
    fn refresh(&mut self) {
        self.state = load_state().unwrap_or_default();
        self.state.sort_php();
        self.sort_vhosts();
        self.config = load_config().unwrap_or_default();
        self.server_status = self
            .state
            .servers
            .iter()
            .map(crate::ops::serve_state)
            .collect();
        self.php_status = self
            .state
            .php_versions
            .iter()
            .map(|p| daemon::status(&php::service_id(&p.version)))
            .collect();
        self.service_status = self
            .state
            .services
            .iter()
            .map(|s| daemon::status(&crate::services::service_id(s.kind)))
            .collect();
        self.parked_vhosts = crate::park::expand_all(&self.state);
        self.parked_unapplied = crate::ops::unapplied_parked_hosts(&self.state).len();
        self.dns_ok = crate::dns::resolver_ok_all(&self.config.local_tlds);
        let brew = Brew::detect().ok();
        // Cheap: each check is one readlink, no `brew` subprocess.
        self.php_needs_repair.clear();
        self.php_floating.clear();
        if let Some(b) = brew.as_ref() {
            for p in &self.state.php_versions {
                match php::keg(b, &p.version) {
                    php::Keg::Missing => self
                        .php_needs_repair
                        .push((p.version.clone(), php::missing_message(b, &p.version))),
                    php::Keg::Floating { actual, .. } => {
                        self.php_floating.push((p.version.clone(), actual))
                    }
                    php::Keg::Pinned { .. } => {}
                }
            }
        }
        self.health = doctor::summary(&doctor::run(brew.as_ref(), &self.config, &self.state));
        self.clamp();
    }

    /// Order the (in-memory) vhost list by the chosen column + direction, so the
    /// display is stable instead of insertion/edit order. Display-only — not
    /// persisted.
    fn sort_vhosts(&mut self) {
        let col = self.vhost_sort_col;
        self.state.vhosts.sort_by(|a, b| {
            let o = match col {
                1 => a.server.cmp(&b.server),
                2 => crate::state::version_key(&a.php_version)
                    .cmp(&crate::state::version_key(&b.php_version)),
                3 => a.docroot.cmp(&b.docroot),
                _ => a.server_name.cmp(&b.server_name),
            }
            // Stable tiebreak on host so equal keys keep a deterministic order.
            .then_with(|| a.server_name.cmp(&b.server_name));
            if self.vhost_sort_asc {
                o
            } else {
                o.reverse()
            }
        });
    }

    fn clamp(&mut self) {
        self.sel_server = self
            .sel_server
            .min(self.state.servers.len().saturating_sub(1));
        self.sel_php = self
            .sel_php
            .min(self.state.php_versions.len().saturating_sub(1));
        self.sel_vhost = self
            .sel_vhost
            .min(self.state.vhosts.len().saturating_sub(1));
        self.sel_service = self
            .sel_service
            .min(self.state.services.len().saturating_sub(1));
        self.sel_parked = self
            .sel_parked
            .min(self.parked_vhosts.len().saturating_sub(1));
    }

    fn focus_len(&self) -> usize {
        self.panel_len(self.focus)
    }

    fn panel_len(&self, panel: Panel) -> usize {
        match panel {
            Panel::Servers => self.state.servers.len(),
            Panel::Php => self.state.php_versions.len(),
            Panel::Vhosts => self.state.vhosts.len(),
            Panel::Parked => self.parked_vhosts.len(),
            Panel::Services => self.state.services.len(),
        }
    }

    fn sel_mut(&mut self) -> &mut usize {
        self.sel_mut_of(self.focus)
    }

    fn sel_mut_of(&mut self, panel: Panel) -> &mut usize {
        match panel {
            Panel::Servers => &mut self.sel_server,
            Panel::Php => &mut self.sel_php,
            Panel::Vhosts => &mut self.sel_vhost,
            Panel::Parked => &mut self.sel_parked,
            Panel::Services => &mut self.sel_service,
        }
    }

    /// Move the focused panel's selection, wrapping around the ends.
    fn move_sel(&mut self, delta: isize) {
        let len = self.focus_len();
        if len == 0 {
            return;
        }
        let sel = self.sel_mut();
        let new = (*sel as isize + delta).rem_euclid(len as isize) as usize;
        *sel = new;
    }

    /// Move a panel's selection by `delta`, clamped to the ends (no wrap). Used
    /// for paging and the mouse wheel, where wrap-around would be jarring.
    fn move_sel_clamped(&mut self, panel: Panel, delta: isize) {
        let len = self.panel_len(panel);
        if len == 0 {
            return;
        }
        let sel = self.sel_mut_of(panel);
        let new = (*sel as isize + delta).clamp(0, len as isize - 1) as usize;
        *sel = new;
    }

    fn cycle_focus(&mut self, forward: bool) {
        // Visual order top→bottom: Servers, Vhosts, Parked, PHP, Services.
        self.focus = match (self.focus, forward) {
            (Panel::Servers, true) => Panel::Vhosts,
            (Panel::Vhosts, true) => Panel::Parked,
            (Panel::Parked, true) => Panel::Php,
            (Panel::Php, true) => Panel::Services,
            (Panel::Services, true) => Panel::Servers,
            (Panel::Servers, false) => Panel::Services,
            (Panel::Services, false) => Panel::Php,
            (Panel::Php, false) => Panel::Parked,
            (Panel::Parked, false) => Panel::Vhosts,
            (Panel::Vhosts, false) => Panel::Servers,
        };
    }

    /// Route a mouse event to a panel. Ignored while a modal is open. The wheel
    /// scrolls (and focuses) the panel under the cursor; a left click focuses a
    /// panel and selects the clicked row.
    fn handle_mouse(&mut self, ev: MouseEvent) {
        if self.modal_open() {
            return;
        }
        match ev.kind {
            // One row per wheel notch — a larger step skips rows in short lists
            // (trackpads emit many events per gesture, so this still feels fast).
            MouseEventKind::ScrollDown => self.scroll_at(ev.column, ev.row, 1),
            MouseEventKind::ScrollUp => self.scroll_at(ev.column, ev.row, -1),
            MouseEventKind::Down(MouseButton::Left) => self.click_at(ev.column, ev.row),
            _ => {}
        }
    }

    fn scroll_at(&mut self, col: u16, row: u16, delta: isize) {
        if let Some(hit) = self.hit_at(col, row) {
            self.focus = hit.panel;
            self.move_sel_clamped(hit.panel, delta);
        }
    }

    fn click_at(&mut self, col: u16, row: u16) {
        let Some(hit) = self.hit_at(col, row) else {
            return;
        };
        self.focus = hit.panel;
        // The PHP panel is a single horizontal row — focus only, no row mapping.
        if hit.panel == Panel::Php || hit.len == 0 {
            return;
        }
        // Content starts on the row just below the top border, so the first row
        // sits *at* content_top — use >= or the first item is unclickable.
        let content_top = hit.rect.y + 1;
        if row >= content_top {
            let visible = (row - content_top) as usize;
            let idx = hit.offset + visible;
            if idx < hit.len {
                *self.sel_mut_of(hit.panel) = idx;
            }
        }
    }

    fn hit_at(&self, col: u16, row: u16) -> Option<PanelHit> {
        self.hit_rects.borrow().iter().copied().find(|h| {
            col >= h.rect.x
                && col < h.rect.x + h.rect.width
                && row >= h.rect.y
                && row < h.rect.y + h.rect.height
        })
    }

    /// True when any modal/confirm is open (input is captured).
    fn modal_open(&self) -> bool {
        self.wizard.is_some()
            || self.server_wizard.is_some()
            || self.settings_modal.is_some()
            || self.php_install.is_some()
            || self.ext_modal.is_some()
            || self.modules_modal.is_some()
            || self.config_modal.is_some()
            || self.php_settings.is_some()
            || self.xdebug_modal.is_some()
            || self.service_picker.is_some()
            || self.service_ports.is_some()
            || self.park_modal.is_some()
            || self.log_modal.is_some()
            || self.doctor_modal.is_some()
            || self.confirm_remove.is_some()
            || self.confirm_remove_php.is_some()
            || self.confirm_remove_server.is_some()
    }

    /// Run an action, capturing success/error into the message line instead of
    /// tearing down the TUI.
    fn act(&mut self, label: &str, result: Result<String>) {
        self.message = match result {
            Ok(msg) => format!("✓ {msg}"),
            Err(e) => format!("✗ {label}: {e}"),
        };
        self.refresh();
    }

    /// Display transform for paths. With the anonymizer on, rewrite the real
    /// home to a generic one so screenshots don't leak the username. Otherwise
    /// abbreviate the home prefix to `~` (paths outside home stay absolute).
    pub fn anon(&self, s: &str) -> String {
        match (self.anonymize, &self.anon_home) {
            (true, Some(home)) => s.replace(home.as_str(), "/Users/andy"),
            (false, Some(home)) => {
                if s == home {
                    "~".to_string()
                } else {
                    s.replace(&format!("{home}/"), "~/")
                }
            }
            _ => s.to_string(),
        }
    }

    fn selected_server_name(&self) -> Option<String> {
        self.state
            .servers
            .get(self.sel_server)
            .map(|s| s.name.clone())
    }

    fn selected_php_version(&self) -> Option<String> {
        self.state
            .php_versions
            .get(self.sel_php)
            .map(|p| p.version.clone())
    }

    fn selected_service(&self) -> Option<crate::state::ServiceKind> {
        self.state.services.get(self.sel_service).map(|s| s.kind)
    }

    fn selected_vhost_name(&self) -> Option<String> {
        self.state
            .vhosts
            .get(self.sel_vhost)
            .map(|v| v.server_name.clone())
    }
}

/// Render a single dashboard frame to plain text using ratatui's TestBackend.
/// Lets us verify TUI layout + data binding without a real terminal.
pub fn snapshot(width: u16, height: u16, modal: &str) -> Result<String> {
    let mut app = App::load()?;
    match modal {
        "wizard" => open_wizard_for_snapshot(&mut app),
        "server" => open_edit_server(&mut app),
        "newserver" => open_new_server(&mut app),
        "settings" => open_settings(&mut app),
        "php" => {
            app.php_install = Some(PhpInstallModal {
                version: "8.".into(),
                error: None,
            })
        }
        "ext" => open_ext_modal(&mut app),
        "modules" => open_modules_modal(&mut app),
        "phpsettings" => open_php_settings(&mut app),
        "xdebug" => open_xdebug_modal(&mut app),
        "service" => app.service_picker = Some(ServicePicker { sel: 0 }),
        "serviceports" => {
            app.focus = Panel::Services;
            open_service_ports(&mut app)
        }
        "park" => open_park_modal(&mut app),
        "doctor" => open_doctor(&mut app),
        "anon" => app.anonymize = true,
        "config" => open_config_modal(&mut app),
        "traffic" => {
            // Synthetic traffic so layout/binding can be verified headless.
            let now = crate::traffic::now_epoch();
            let mut events = Vec::new();
            // A rough wave: more events for recent seconds, so the sparkline
            // shows real scaling instead of a flat block.
            for i in 0..600u64 {
                let age = (i * i / 41) % 120;
                let sec = now.saturating_sub(age);
                let (host, server, status, ms) = match i % 7 {
                    0 => ("grav.test", "apache", 200, 12.0),
                    1 => ("grav.test", "apache", 200, 8.5),
                    2 => ("app.caddy", "caddy", 404, 2.0),
                    3 => ("app.caddy", "caddy", 200, 30.0),
                    4 => ("api.test", "nginx", 500, 120.0),
                    5 => ("grav.test", "apache", 301, 1.0),
                    _ => ("api.test", "nginx", 200, 22.0),
                };
                events.push(crate::traffic::AccessEvent {
                    epoch_sec: sec,
                    time_hms: "10:11:12".into(),
                    server: server.into(),
                    host: host.into(),
                    method: "GET".into(),
                    path: format!("/page/{}", i % 5),
                    status,
                    bytes: 4096,
                    duration_ms: ms,
                });
            }
            app.traffic = Some(crate::traffic::Monitor::with_events(events));
            app.traffic_view = true;
        }
        "log" => {
            app.log_modal = Some(LogModal {
                label: "server-caddy".into(),
                lines: vec![
                    "[caddy] serving on :80".into(),
                    "[caddy] tls handshake ok".into(),
                ],
                scroll: 0,
            })
        }
        _ => {}
    }
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|f| ui::render(f, &app))?;
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            if let Some(cell) = buf.cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    Ok(out)
}

pub async fn run(traffic_view: bool) -> Result<()> {
    if load_config().is_err() {
        println!("reeve is not configured. Run `reeve init` first.");
        return Ok(());
    }

    let mut terminal = setup_terminal()?;
    let mut app = App::load()?;
    // `reeve traffic` lands directly in the live traffic monitor.
    if traffic_view {
        open_traffic(&mut app);
    }
    let res = run_loop(&mut terminal, &mut app);
    restore_terminal(&mut terminal)?;
    res
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    loop {
        if app.force_clear {
            terminal.clear()?;
            app.force_clear = false;
        }
        // Pull any newly-tailed access-log events into the traffic buffer
        // (cheap channel drain; the tailer threads do the real work).
        if let Some(m) = app.traffic.as_mut() {
            m.ingest();
        }

        terminal.draw(|f| ui::render(f, app))?;
        // ratatui can't store OSC 8 in its cell buffer, so stamp the recorded
        // URL regions as real hyperlinks straight onto the backend after draw.
        emit_hyperlinks(terminal, app)?;

        // Poll with a timeout so statuses refresh even without keypresses.
        // The traffic view redraws fast so its chart scrolls smoothly.
        let tick = if app.traffic_view { 250 } else { 2000 };
        if event::poll(Duration::from_millis(tick))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(app, key.code, key.modifiers);
                }
                Event::Mouse(ev) => app.handle_mouse(ev),
                _ => {}
            }
        } else if !app.traffic_view {
            // Status refresh shells out (launchctl et al) — skip it while the
            // traffic view is up; it refreshes once on close.
            app.refresh();
        }

        // A queued PHP install runs outside the alternate screen so brew's
        // (long) output is visible, then we resume the dashboard.
        if let Some(ver) = app.pending_install.take() {
            run_install_suspended(terminal, app, &ver)?;
        }
        if let Some(ver) = app.pending_pin.take() {
            run_pin_suspended(terminal, app, &ver)?;
        }

        // A queued extension add/remove (pecl is slow) runs the same way.
        if let Some(pe) = app.pending_ext.take() {
            run_ext_suspended(terminal, app, pe)?;
        }

        // Enabling Xdebug may need to build it via pecl — same suspend treatment.
        if let Some((ver, changes)) = app.pending_xdebug.take() {
            run_xdebug_suspended(terminal, app, &ver, &changes)?;
        }

        // Starting a service may need a (slow) brew install — same treatment.
        if let Some(kind) = app.pending_service.take() {
            run_service_start_suspended(terminal, app, kind)?;
        }

        // Starting a server may need to install its backend — same treatment.
        if let Some(name) = app.pending_server.take() {
            run_server_start_suspended(terminal, app, &name)?;
        }

        // DNS setup escalates for the root resolver write. With a GUI admin
        // dialog it runs in place (the dialog floats over the dashboard);
        // without one it needs the terminal for an interactive sudo prompt, so
        // it runs suspended.
        if std::mem::take(&mut app.pending_dns) {
            run_dns_setup(terminal, app)?;
        }

        if app.should_quit {
            return Ok(());
        }
    }
}

fn handle_key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    // The full-screen traffic view captures all input while showing.
    if app.traffic_view {
        traffic::handle_key(app, code);
        return;
    }
    // Modals capture all input while open.
    if app.confirm_remove.is_some() {
        handle_confirm_key(app, code);
        return;
    }
    if app.wizard.is_some() {
        handle_wizard_key(app, code);
        return;
    }
    if app.server_wizard.is_some() {
        handle_server_wizard_key(app, code);
        return;
    }
    if app.settings_modal.is_some() {
        handle_settings_key(app, code);
        return;
    }
    if app.php_install.is_some() {
        handle_php_install_key(app, code);
        return;
    }
    if app.confirm_remove_php.is_some() {
        handle_php_confirm_key(app, code);
        return;
    }
    if app.confirm_remove_server.is_some() {
        handle_server_confirm_key(app, code);
        return;
    }
    if app.ext_modal.is_some() {
        handle_ext_key(app, code);
        return;
    }
    if app.modules_modal.is_some() {
        handle_modules_key(app, code);
        return;
    }
    if app.config_modal.is_some() {
        handle_config_key(app, code);
        return;
    }
    if app.php_settings.is_some() {
        handle_php_settings_key(app, code);
        return;
    }
    if app.xdebug_modal.is_some() {
        handle_xdebug_key(app, code);
        return;
    }
    if app.service_picker.is_some() {
        handle_service_picker_key(app, code);
        return;
    }
    if app.service_ports.is_some() {
        handle_service_ports_key(app, code);
        return;
    }
    if app.park_modal.is_some() {
        handle_park_key(app, code);
        return;
    }
    if app.log_modal.is_some() {
        handle_log_key(app, code);
        return;
    }
    if app.doctor_modal.is_some() {
        // Any key dismisses the read-only doctor report.
        app.doctor_modal = None;
        return;
    }
    match code {
        KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
        KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => app.should_quit = true,
        KeyCode::Tab => app.cycle_focus(true),
        KeyCode::BackTab => app.cycle_focus(false),
        // Any arrow (or hjkl) moves the selection within the focused panel.
        // Left/Right matter for the horizontal PHP row; Up/Down for the lists.
        KeyCode::Up | KeyCode::Char('k') | KeyCode::Left | KeyCode::Char('h') => app.move_sel(-1),
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Right | KeyCode::Char('l') => app.move_sel(1),
        // Page/Home/End scroll the focused (possibly long) list — clamped, no wrap.
        KeyCode::PageUp => app.move_sel_clamped(app.focus, -10),
        KeyCode::PageDown => app.move_sel_clamped(app.focus, 10),
        KeyCode::Home => app.move_sel_clamped(app.focus, isize::MIN / 2),
        KeyCode::End => app.move_sel_clamped(app.focus, isize::MAX / 2),
        KeyCode::Enter => match app.focus {
            // Enter activates: starts a server / restarts a PHP FPM master.
            Panel::Servers => start_selected_server(app),
            Panel::Php => restart_selected_fpm(app),
            Panel::Vhosts | Panel::Parked => {}
            Panel::Services => start_selected_service(app),
        },
        KeyCode::Char('s') if app.focus == Panel::Servers => open_settings(app),
        KeyCode::Char('m') if app.focus == Panel::Servers => open_modules_modal(app),
        KeyCode::Char('s') if app.focus == Panel::Php => open_php_settings(app),
        KeyCode::Char('s') if app.focus == Panel::Services => open_service_ports(app),
        KeyCode::Char('x') if app.focus == Panel::Servers => {
            if let Some(name) = app.selected_server_name() {
                let r = ops::stop_server(&name).map(|_| format!("stopped '{name}'"));
                app.act("stop", r);
            }
        }
        // 'x' = stop, consistently across panels.
        KeyCode::Char('x') if app.focus == Panel::Php => {
            if let Some(ver) = app.selected_php_version() {
                let r = ops::stop_fpm(&ver).map(|_| format!("stopped FPM {ver}"));
                app.act("stop", r);
            }
        }
        KeyCode::Char('x') if app.focus == Panel::Services => {
            if let Some(kind) = app.selected_service() {
                let r = ops::stop_service(kind).map(|_| format!("stopped '{kind}'"));
                app.act("stop", r);
            }
        }
        // 'X' = Xdebug toggle (PHP) — moved off 'x' so 'x' can mean stop.
        KeyCode::Char('X') if app.focus == Panel::Php => toggle_xdebug(app),
        KeyCode::Char('o') if app.focus == Panel::Php => open_xdebug_modal(app),
        // 'r' = restart, consistently across panels. For a vhost (no process of
        // its own) it re-applies the owning server(s).
        KeyCode::Char('r') => match app.focus {
            Panel::Servers => {
                if let Some(name) = app.selected_server_name() {
                    let r = ops::restart_server(&name)
                        .map(|st| format!("restarted '{name}' — {}", st.as_str()));
                    app.act("restart", r);
                }
            }
            Panel::Php => restart_selected_fpm(app),
            Panel::Vhosts | Panel::Parked => {
                let r = apply_all();
                app.act("restart", r);
            }
            Panel::Services => {
                if let Some(kind) = app.selected_service() {
                    let r = ops::restart_service(kind)
                        .map(|st| format!("restarted '{kind}' — {}", st.as_str()));
                    app.act("restart", r);
                }
            }
        },
        KeyCode::Char('a') => {
            let r = apply_all();
            app.act("apply", r);
        }
        KeyCode::Char('n') => match app.focus {
            // 'n' = new, scoped to the focused panel: server / vhost / PHP install.
            Panel::Servers => open_new_server(app),
            Panel::Vhosts => open_wizard(app),
            Panel::Php => {
                app.php_install = Some(PhpInstallModal {
                    version: String::new(),
                    error: None,
                })
            }
            // Parked sites are created by parking a directory ('p' on Vhosts).
            Panel::Parked => open_park_modal(app),
            Panel::Services => app.service_picker = Some(ServicePicker { sel: 0 }),
        },
        KeyCode::Char('v') => validate_all(app),
        KeyCode::Char('p') if matches!(app.focus, Panel::Vhosts | Panel::Parked) => {
            open_park_modal(app)
        }
        // Sort the vhost list by column 1-4 (host/server/php/path); pressing the
        // same column again toggles ascending/descending.
        KeyCode::Char(c @ '1'..='4') if app.focus == Panel::Vhosts => {
            let col = c as usize - '1' as usize;
            if app.vhost_sort_col == col {
                app.vhost_sort_asc = !app.vhost_sort_asc;
            } else {
                app.vhost_sort_col = col;
                app.vhost_sort_asc = true;
            }
            app.sort_vhosts();
        }
        KeyCode::Char('L') => open_log(app),
        KeyCode::Char('t') => open_traffic(app),
        // Secret screenshot anonymizer (not advertised in the key bar): toggle
        // rewriting the real home path to /Users/andy in displayed paths.
        KeyCode::Char('~') => {
            app.anonymize = !app.anonymize;
            app.message = if app.anonymize {
                "anonymizer on — paths show /Users/andy".into()
            } else {
                "anonymizer off".into()
            };
        }
        KeyCode::Char('?') => open_doctor(app),
        KeyCode::Char('T') => {
            app.message = "installing mkcert CA into the trust store…".into();
            let r = Brew::detect()
                .and_then(|brew| ssl::ensure_ca(&brew))
                // PHP's own HTTPS calls should trust local sites as well; its
                // conf.d only changes once, so this is cheap on later presses.
                .and_then(|newly| ops::sync_php_ca_trust().map(|_| newly))
                .map(|newly| {
                    if newly {
                        "✓ mkcert CA installed — local HTTPS is now trusted (restart the browser)"
                            .to_string()
                    } else {
                        "✓ mkcert CA already trusted — local HTTPS works".to_string()
                    }
                });
            app.act("ssl trust", r);
            // mkcert may pop an admin dialog — repaint to clear artifacts.
            app.force_clear = true;
        }
        KeyCode::Char('c') => open_config_modal(app),
        KeyCode::Delete | KeyCode::Backspace | KeyCode::Char('R') => match app.focus {
            // Remove the focused item (always behind a confirm). 'R' is the
            // letter alias so removal is the same key in every panel.
            Panel::Servers => {
                if let Some(name) = app.selected_server_name() {
                    app.confirm_remove_server = Some(name);
                }
            }
            Panel::Vhosts => {
                if let Some(name) = app.selected_vhost_name() {
                    app.confirm_remove = Some(name);
                }
            }
            Panel::Php => {
                if let Some(ver) = app.selected_php_version() {
                    app.confirm_remove_php = Some(ver);
                }
            }
            // Parked sites are derived — remove the park itself, not a site.
            Panel::Parked => open_park_modal(app),
            Panel::Services => {
                if let Some(kind) = app.selected_service() {
                    let r = ops::remove_service(kind).map(|_| format!("removed '{kind}'"));
                    app.act("remove", r);
                }
            }
        },
        KeyCode::Char('d') if app.focus == Panel::Php => {
            if let Some(ver) = app.selected_php_version() {
                let r = ops::set_default_php(&ver).map(|restarted| {
                    if restarted.is_empty() {
                        format!("default PHP set to {ver}")
                    } else {
                        format!(
                            "default PHP set to {ver} — restarted {}",
                            restarted.join(", ")
                        )
                    }
                });
                app.act("default", r);
            }
        }
        // 'C' = make the selected version the CLI `php` (points the ~/.reeve/bin
        // shim). Mirrors `reeve php cli <ver>` without leaving the dashboard.
        KeyCode::Char('C') if app.focus == Panel::Php => {
            if let Some(ver) = app.selected_php_version() {
                let r = ops::set_cli_php(&ver).map(|on_path| {
                    if on_path {
                        format!("CLI php → {ver}")
                    } else {
                        format!("CLI php → {ver} (add ~/.reeve/bin to PATH to activate)")
                    }
                });
                app.act("cli php", r);
            }
        }
        KeyCode::Char('e') => match app.focus {
            Panel::Vhosts => open_edit_wizard(app),
            Panel::Servers => open_edit_server(app),
            Panel::Php => open_ext_modal(app),
            Panel::Parked | Panel::Services => {}
        },
        // Heal an unpinned version. Global rather than PHP-panel-only: the
        // notice is what prompts the keypress, and it stays visible whatever
        // panel has focus. With the PHP panel focused the selected version
        // wins, otherwise the first unpinned one.
        KeyCode::Char('H') if !app.php_needs_repair.is_empty() => {
            let target = app
                .selected_php_version()
                .filter(|v| app.php_needs_repair.iter().any(|(u, _)| u == v))
                .or_else(|| app.php_needs_repair.first().map(|(v, _)| v.clone()));
            if let Some(v) = target {
                app.message = format!("pinning PHP {v}…");
                app.pending_pin = Some(v);
            }
        }
        KeyCode::Char('D') => {
            // Queue it: run_loop runs DNS setup after this key is handled, so it
            // can suspend the dashboard first when escalation needs an
            // interactive terminal `sudo` (no GUI admin dialog available).
            app.message = "requesting admin access for DNS setup…".into();
            app.pending_dns = true;
        }
        _ => {}
    }
}

/// Open the read-only log viewer for the focused row's service. Vhosts show
/// their owning server's log (vhosts don't have a log of their own).
fn open_log(app: &mut App) {
    let label = match app.focus {
        Panel::Servers => app.selected_server_name().map(|n| format!("server-{n}")),
        Panel::Php => app.selected_php_version().map(|v| format!("php-{v}")),
        Panel::Vhosts => app
            .state
            .vhosts
            .get(app.sel_vhost)
            .map(|v| format!("server-{}", v.server)),
        // A parked site has no log of its own — show its owning server's.
        Panel::Parked => app
            .parked_vhosts
            .get(app.sel_parked)
            .map(|v| format!("server-{}", v.server)),
        Panel::Services => app.selected_service().map(crate::services::service_id),
    };
    let Some(label) = label else {
        app.message = "nothing selected to show a log for".into();
        return;
    };
    match logs::resolve(&app.state, &label) {
        Ok(path) => {
            let lines = logs::tail_lines(&path, LOG_TAIL_LINES);
            app.log_modal = Some(LogModal {
                label,
                lines,
                scroll: 0,
            });
        }
        Err(e) => app.message = format!("✗ log: {e}"),
    }
}

/// Open the full-screen traffic view, starting (or rebuilding, if the server
/// list changed) the access-log collector. The collector keeps running after
/// the view closes so its history survives reopening.
fn open_traffic(app: &mut App) {
    let names: Vec<String> = app.state.servers.iter().map(|s| s.name.clone()).collect();
    if names.is_empty() {
        app.message = "no servers to monitor — add one first".into();
        return;
    }
    let rebuild = app
        .traffic
        .as_ref()
        .map(|m| m.servers != names)
        .unwrap_or(true);
    if rebuild {
        match crate::traffic::Monitor::start(&app.state) {
            Ok(m) => app.traffic = Some(m),
            Err(e) => {
                app.message = format!("✗ traffic: {e}");
                return;
            }
        }
    }
    app.traffic_view = true;
}

/// Open the full doctor report as a modal (the title only shows a dot).
fn open_doctor(app: &mut App) {
    let brew = Brew::detect().ok();
    let checks = doctor::run(brew.as_ref(), &app.config, &app.state);
    let lines = checks
        .into_iter()
        .map(|c| (c.health, format!("{:<16} {}", c.name, c.detail)))
        .collect();
    app.doctor_modal = Some(DoctorModal { lines });
}

/// Scroll / close the log viewer.
fn handle_log_key(app: &mut App, code: KeyCode) {
    let Some(m) = app.log_modal.as_mut() else {
        return;
    };
    let max = m.lines.len().saturating_sub(1);
    match code {
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('L') => app.log_modal = None,
        KeyCode::Up | KeyCode::Char('k') => m.scroll = m.scroll.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => m.scroll = (m.scroll + 1).min(max),
        KeyCode::PageUp => m.scroll = m.scroll.saturating_sub(20),
        KeyCode::PageDown => m.scroll = (m.scroll + 20).min(max),
        KeyCode::Home => m.scroll = 0,
        KeyCode::End => m.scroll = max,
        _ => {}
    }
}

/// Which backends (parallel to `BACKENDS`) have their brew formula installed.
fn backends_installed() -> [bool; 4] {
    let mut out = [false; 4];
    if let Ok(brew) = Brew::detect() {
        for (i, b) in BACKENDS.iter().enumerate() {
            out[i] = brew.is_installed(crate::backends::backend_for(*b).formula());
        }
    }
    out
}

/// Open the server-edit modal for the selected server.
fn open_edit_server(app: &mut App) {
    let Some(s) = app.state.servers.get(app.sel_server).cloned() else {
        return;
    };
    let backend_idx = BACKENDS.iter().position(|b| *b == s.backend).unwrap_or(0);
    app.server_wizard = Some(ServerWizard {
        backend_idx,
        http: s.http_port.to_string(),
        https: s.https_port.to_string(),
        default_site: s.default_site,
        preset_idx: crate::state::Framework::all()
            .iter()
            .position(|f| *f == s.default_preset)
            .unwrap_or(0),
        default_root: s.default_root.clone().unwrap_or_default(),
        field: 0,
        error: None,
        editing: Some(s.name),
        installed: backends_installed(),
    });
}

/// Open the new-server wizard with sane defaults (caddy on 80/443).
fn open_new_server(app: &mut App) {
    app.server_wizard = Some(ServerWizard {
        backend_idx: 0,
        http: "80".into(),
        https: "443".into(),
        default_site: false,
        preset_idx: 0,
        default_root: String::new(),
        field: 0,
        error: None,
        editing: None,
        installed: backends_installed(),
    });
}

/// Open the park manager (list existing parks + add form). Needs a server and
/// a PHP version to point parked sites at.
/// Load an existing park's settings into the modal's form. "Manage parks" is
/// also how a park is edited — re-parking the same directory replaces it — so
/// the form has to show what that park is actually configured with. Seeded from
/// `sites_root` instead, it showed a directory and PHP version the user had
/// never chosen, and submitting would quietly park a second directory.
fn seed_park_form(app: &mut App, idx: usize) {
    let Some(park) = app.state.parks.get(idx).cloned() else {
        return;
    };
    let server_idx = app.state.servers.iter().position(|s| s.name == park.server);
    let php_idx = app
        .state
        .php_versions
        .iter()
        .position(|p| p.version == park.php_version);
    let Some(m) = app.park_modal.as_mut() else {
        return;
    };
    m.dir = park.root;
    m.ssl = park.ssl;
    if let Some(i) = server_idx {
        m.server_idx = i;
    }
    if let Some(i) = php_idx {
        m.php_idx = i;
    }
}

fn open_park_modal(app: &mut App) {
    if app.state.servers.is_empty() {
        app.message = "Add a server first: `reeve server add caddy`".into();
        return;
    }
    if app.state.php_versions.is_empty() {
        app.message = "Install a PHP version first: `reeve php install 8.3`".into();
        return;
    }
    let has_parks = !app.state.parks.is_empty();
    app.park_modal = Some(ParkModal {
        dir: format!("{}/", app.config.sites_root.trim_end_matches('/')),
        server_idx: app.sel_server.min(app.state.servers.len() - 1),
        php_idx: app.sel_php.min(app.state.php_versions.len() - 1),
        ssl: false,
        sel_park: 0,
        // With parks already set up, open on the list (field 0) with the first
        // one loaded into the form, so ↑↓ picks which park to edit; otherwise
        // go straight to the empty add form's first field.
        field: usize::from(!has_parks),
        error: None,
    });
    if has_parks {
        seed_park_form(app, 0);
    }
}

fn handle_park_key(app: &mut App, code: KeyCode) {
    let park_count = app.state.parks.len();
    let php_len = app.state.php_versions.len();
    let srv_len = app.state.servers.len();
    let m = app.park_modal.as_mut().unwrap();
    let cyc = |i: usize, len: usize, fwd: bool| {
        if len == 0 {
            0
        } else if fwd {
            (i + 1) % len
        } else {
            (i + len - 1) % len
        }
    };
    match code {
        KeyCode::Esc => app.park_modal = None,
        KeyCode::Enter => submit_park(app),
        KeyCode::Tab => m.field = (m.field + 1) % PARK_FIELDS,
        KeyCode::BackTab => m.field = (m.field + PARK_FIELDS - 1) % PARK_FIELDS,
        // Field 0 is the existing-parks list: ↑↓ select, del removes.
        KeyCode::Up if m.field == 0 => {
            m.sel_park = m.sel_park.saturating_sub(1);
            let i = m.sel_park;
            seed_park_form(app, i);
        }
        KeyCode::Down if m.field == 0 => {
            m.sel_park = (m.sel_park + 1).min(park_count.saturating_sub(1));
            let i = m.sel_park;
            seed_park_form(app, i);
        }
        KeyCode::Delete | KeyCode::Backspace if m.field == 0 => {
            if let Some(p) = app.state.parks.get(m.sel_park) {
                let root = p.root.clone();
                // Auto-apply too, so the sites stop being served right away
                // rather than lingering until the next apply.
                let r = ops::remove_park(&root)
                    .and_then(|()| apply_all())
                    .map(|msg| format!("unparked {root} — {msg}"));
                app.act("unpark", r);
            }
        }
        // Add-form fields.
        KeyCode::Up => m.field = (m.field + PARK_FIELDS - 1) % PARK_FIELDS,
        KeyCode::Down => m.field = (m.field + 1) % PARK_FIELDS,
        KeyCode::Backspace if m.field == 1 => {
            m.dir.pop();
        }
        KeyCode::Char(c) if m.field == 1 => m.dir.push(c),
        KeyCode::Left if m.field == 2 => m.server_idx = cyc(m.server_idx, srv_len, false),
        KeyCode::Right | KeyCode::Char(' ') if m.field == 2 => {
            m.server_idx = cyc(m.server_idx, srv_len, true)
        }
        KeyCode::Left if m.field == 3 => m.php_idx = cyc(m.php_idx, php_len, false),
        KeyCode::Right | KeyCode::Char(' ') if m.field == 3 => {
            m.php_idx = cyc(m.php_idx, php_len, true)
        }
        KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if m.field == 4 => m.ssl = !m.ssl,
        _ => {}
    }
}

fn submit_park(app: &mut App) {
    let m = app.park_modal.as_ref().unwrap();
    let dir = expand_tilde_tui(m.dir.trim());
    let server = app.state.servers.get(m.server_idx).map(|s| s.name.clone());
    let php = app
        .state
        .php_versions
        .get(m.php_idx)
        .map(|p| p.version.clone());
    let ssl = m.ssl;
    // Editing an existing park keeps its TLD: the form has no TLD field, so
    // defaulting to the first configured one would silently move every site in
    // a `--tld lan` park over to `.test`.
    let tld = app
        .state
        .parks
        .iter()
        .find(|p| p.root == dir)
        .map(|p| p.tld.clone())
        .or_else(|| app.config.local_tlds.first().cloned())
        .unwrap_or_else(|| "test".into());

    let (Some(server), Some(php)) = (server, php) else {
        if let Some(m) = app.park_modal.as_mut() {
            m.error = Some("Pick a server and a PHP version".into());
        }
        return;
    };
    match ops::add_park(&dir, &server, &php, &tld, ssl) {
        Ok(n) => {
            app.park_modal = None;
            // Auto-apply, matching vhost add/edit. The parked list is derived
            // from state, so it shows the new PHP version (or server, or TLD)
            // the moment the park is saved — while the running server carries
            // on serving the old one until it is re-rendered. Leaving that to a
            // separate keypress means the dashboard and the sites disagree.
            let tail = match apply_all() {
                Ok(msg) => format!("— {msg}"),
                Err(e) => format!("— saved, but apply failed: {e}"),
            };
            app.message = format!("✓ parked {dir} → *.{tld} ({n} site(s)) {tail}");
            app.refresh();
        }
        Err(e) => {
            if let Some(m) = app.park_modal.as_mut() {
                m.error = Some(e.to_string());
            }
        }
    }
}

/// Expand a leading `~` to the home directory.
fn expand_tilde_tui(path: &str) -> String {
    crate::state::expand_tilde(path)
}

/// Derive a unique instance name from the backend (caddy, caddy2, caddy3, …).
fn unique_server_name(state: &State, backend: Backend) -> String {
    let base = backend.to_string();
    if !state.servers.iter().any(|s| s.name == base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}{n}"))
        .find(|cand| !state.servers.iter().any(|s| &s.name == cand))
        .unwrap_or(base)
}

fn handle_server_wizard_key(app: &mut App, code: KeyCode) {
    let w = app.server_wizard.as_mut().unwrap();
    match code {
        KeyCode::Esc => app.server_wizard = None,
        KeyCode::Enter => submit_server_wizard(app),
        KeyCode::Tab | KeyCode::Down => w.field = (w.field + 1) % SERVER_FIELDS,
        KeyCode::BackTab | KeyCode::Up => w.field = (w.field + SERVER_FIELDS - 1) % SERVER_FIELDS,
        KeyCode::Left if w.field == 0 => {
            w.backend_idx = (w.backend_idx + BACKENDS.len() - 1) % BACKENDS.len()
        }
        KeyCode::Right | KeyCode::Char(' ') if w.field == 0 => {
            w.backend_idx = (w.backend_idx + 1) % BACKENDS.len()
        }
        // Default-site toggle.
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if w.field == 3 => {
            w.default_site = !w.default_site
        }
        // Default-site preset cycle.
        KeyCode::Left if w.field == 4 => {
            let n = crate::state::Framework::all().len();
            w.preset_idx = (w.preset_idx + n - 1) % n;
        }
        KeyCode::Right | KeyCode::Char(' ') if w.field == 4 => {
            w.preset_idx = (w.preset_idx + 1) % crate::state::Framework::all().len();
        }
        KeyCode::Backspace => match w.field {
            1 => {
                w.http.pop();
            }
            2 => {
                w.https.pop();
            }
            5 => {
                w.default_root.pop();
            }
            _ => {}
        },
        // Default-root is a free-text path field (any character).
        KeyCode::Char(c) if w.field == 5 => w.default_root.push(c),
        // Ports accept digits only.
        KeyCode::Char(c) if c.is_ascii_digit() => match w.field {
            1 => w.http.push(c),
            2 => w.https.push(c),
            _ => {}
        },
        _ => {}
    }
}

fn submit_server_wizard(app: &mut App) {
    let w = app.server_wizard.as_ref().unwrap();
    let editing = w.editing.clone();
    let backend = BACKENDS[w.backend_idx];
    let default_site = w.default_site;
    let default_preset = crate::state::Framework::all()[w.preset_idx];
    let default_root = {
        let r = w.default_root.trim();
        (!r.is_empty()).then(|| expand_tilde_tui(r))
    };
    let http: Result<u16, _> = w.http.parse();
    let https: Result<u16, _> = w.https.parse();

    let set_err = |app: &mut App, msg: String| {
        if let Some(w) = app.server_wizard.as_mut() {
            w.error = Some(msg);
        }
    };

    let (Ok(http), Ok(https)) = (http, https) else {
        set_err(app, "Ports must be numbers (1-65535)".into());
        return;
    };
    if http == 0 || https == 0 {
        set_err(app, "Ports must be non-zero".into());
        return;
    }

    let result = (|| -> anyhow::Result<String> {
        let mut state = load_state()?;
        match &editing {
            // Edit: update the existing server (conflict-check against others).
            Some(name) => {
                for s in state.servers.iter().filter(|s| &s.name != name) {
                    if [s.http_port, s.https_port]
                        .iter()
                        .any(|p| *p == http || *p == https)
                    {
                        anyhow::bail!("port {http}/{https} conflicts with server '{}'", s.name);
                    }
                }
                let srv = state
                    .servers
                    .iter_mut()
                    .find(|s| &s.name == name)
                    .ok_or_else(|| anyhow::anyhow!("server '{name}' not found"))?;
                srv.backend = backend;
                srv.http_port = http;
                srv.https_port = https;
                srv.default_site = default_site;
                srv.default_preset = default_preset;
                srv.default_root = default_root;
                crate::state::save_state(&state)?;
                Ok(format!(
                    "updated '{name}' ({backend} :{http}/:{https}) — press 'r' to apply"
                ))
            }
            // Create: add a new instance (add_server checks dup name + port clash).
            None => {
                let name = unique_server_name(&state, backend);
                state.add_server(crate::state::Server {
                    name: name.clone(),
                    backend,
                    http_port: http,
                    https_port: https,
                    enabled: false,
                    default_site,
                    default_preset,
                    default_root,
                    settings: Default::default(),
                    modules: Vec::new(),
                })?;
                crate::state::save_state(&state)?;
                Ok(format!(
                    "added {backend} server '{name}' (:{http}/:{https}) — press enter to start"
                ))
            }
        }
    })();

    match result {
        Ok(msg) => {
            let creating = editing.is_none();
            app.server_wizard = None;
            app.message = format!("✓ {msg}");
            app.refresh();
            // Jump focus to the freshly-added server for an easy start.
            if creating && !app.state.servers.is_empty() {
                app.focus = Panel::Servers;
                app.sel_server = app.state.servers.len() - 1;
            }
        }
        Err(e) => set_err(app, e.to_string()),
    }
}

/// Confirm-key handler for "remove server <name>?".
fn handle_server_confirm_key(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            if let Some(name) = app.confirm_remove_server.take() {
                let r = remove_server(&name)
                    .map(|n| format!("removed server '{name}' (and {n} vhost(s))"));
                app.act("remove server", r);
            }
        }
        _ => app.confirm_remove_server = None,
    }
}

/// Stop + unmanage a server and drop it (with its vhosts) from state.
/// Returns the number of vhosts removed.
fn remove_server(name: &str) -> Result<usize> {
    let mut state = load_state()?;
    let Some(server) = state.servers.iter().find(|s| s.name == name).cloned() else {
        anyhow::bail!("server '{name}' not found");
    };
    // Tear down its launchd service (best-effort; it may already be stopped).
    daemon::uninstall(&crate::backends::server_service_id(&server)).ok();
    state.servers.retain(|s| s.name != name);
    let before = state.vhosts.len();
    state.vhosts.retain(|v| v.server != name);
    let removed = before - state.vhosts.len();
    crate::state::save_state(&state)?;
    Ok(removed)
}

/// Run every server's native config test, summarizing into the message line.
fn validate_all(app: &mut App) {
    let result = (|| -> anyhow::Result<String> {
        let brew = Brew::detect()?;
        let state = load_state()?;
        if state.servers.is_empty() {
            return Ok("no servers to validate".into());
        }
        let mut failures = Vec::new();
        for s in &state.servers {
            if let Err(e) = crate::backends::backend_for(s.backend).validate(s, &brew) {
                let first = e
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("invalid")
                    .to_string();
                failures.push(format!("{}: {first}", s.name));
            }
        }
        if failures.is_empty() {
            Ok(format!(
                "all {} server config(s) valid",
                state.servers.len()
            ))
        } else {
            anyhow::bail!("{}", failures.join("; "))
        }
    })();
    app.act("validate", result);
}

/// Open the PHP extensions manager for the selected version.
fn open_ext_modal(app: &mut App) {
    let Some(ver) = app.selected_php_version() else {
        app.message = "No PHP version selected".into();
        return;
    };
    match Brew::detect().and_then(|brew| php::extensions::list(&brew, &ver)) {
        Ok(mut loaded) => {
            loaded.sort_by_key(|s| s.to_lowercase());
            app.ext_modal = Some(ExtModal {
                version: ver,
                loaded,
                input: String::new(),
                sel: 0,
                error: None,
            });
        }
        Err(e) => app.message = format!("✗ extensions: {e}"),
    }
}

/// Key handling for the extensions modal: type a name + Enter to add; with the
/// input empty, ↑↓ select and Enter/Del remove the highlighted extension.
fn handle_ext_key(app: &mut App, code: KeyCode) {
    let m = app.ext_modal.as_mut().unwrap();
    m.error = None;
    let queue_remove = |app: &mut App| {
        let m = app.ext_modal.as_ref().unwrap();
        if let Some(name) = m.loaded.get(m.sel).cloned() {
            let ver = m.version.clone();
            app.ext_modal = None;
            app.pending_ext = Some(PendingExt {
                version: ver,
                action: ExtAction::Remove(name),
            });
        }
    };
    match code {
        KeyCode::Esc => app.ext_modal = None,
        KeyCode::Up => m.sel = m.sel.saturating_sub(1),
        KeyCode::Down if !m.loaded.is_empty() => {
            m.sel = (m.sel + 1).min(m.loaded.len() - 1);
        }
        KeyCode::Delete => queue_remove(app),
        KeyCode::Enter => {
            let name = m.input.trim().to_string();
            if name.is_empty() {
                // No text typed → remove the highlighted loaded extension.
                queue_remove(app);
            } else if m.loaded.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                m.error = Some(format!("{name} is already loaded"));
            } else {
                let ver = m.version.clone();
                app.ext_modal = None;
                app.pending_ext = Some(PendingExt {
                    version: ver,
                    action: ExtAction::Add(name),
                });
            }
        }
        KeyCode::Backspace => {
            m.input.pop();
        }
        KeyCode::Char(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => m.input.push(c),
        _ => {}
    }
}

/// Open the Apache module picker for the selected server.
fn open_modules_modal(app: &mut App) {
    let Some(server) = app.state.servers.get(app.sel_server).cloned() else {
        app.message = "No server selected".into();
        return;
    };
    if server.backend != crate::state::Backend::Apache {
        // nginx modules are compile-time and Caddy needs an xcaddy rebuild, so
        // there's genuinely nothing to pick for the other backends.
        app.message = format!("{} has no loadable modules — Apache only", server.backend);
        return;
    }
    let catalog = match Brew::detect()
        .and_then(|brew| crate::backends::apache_modules::catalog(&brew, &server))
    {
        Ok(c) => c,
        Err(e) => {
            app.message = format!("✗ modules: {e}");
            return;
        }
    };
    use crate::backends::apache_modules::Origin;
    let rows = catalog
        .into_iter()
        .map(|m| ModuleRow {
            locked: m.origin != Origin::Optional,
            enabled: m.enabled || m.origin != Origin::Optional,
            implied: m.implied,
            name: m.name,
        })
        .collect();
    app.modules_modal = Some(ModulesModal {
        server_name: server.name,
        rows,
        filter: String::new(),
        sel: 0,
        error: None,
        busy: false,
    });
}

/// Key handling for the module picker: type to filter, ↑↓ to move, space to
/// toggle, enter to save + apply.
fn handle_modules_key(app: &mut App, code: KeyCode) {
    let m = app.modules_modal.as_mut().unwrap();
    m.error = None;
    let vis = m.visible();
    match code {
        KeyCode::Esc => app.modules_modal = None,
        KeyCode::Enter => submit_modules(app),
        KeyCode::Up => m.sel = m.sel.saturating_sub(1),
        KeyCode::Down if !vis.is_empty() => m.sel = (m.sel + 1).min(vis.len() - 1),
        KeyCode::PageUp => m.sel = m.sel.saturating_sub(10),
        KeyCode::PageDown if !vis.is_empty() => m.sel = (m.sel + 10).min(vis.len() - 1),
        KeyCode::Home => m.sel = 0,
        KeyCode::End if !vis.is_empty() => m.sel = vis.len() - 1,
        // Module names never contain a space, so space is free to mean toggle.
        KeyCode::Char(' ') => {
            let Some(&idx) = vis.get(m.sel) else { return };
            if m.rows[idx].locked {
                m.error = Some(format!("{} is always loaded", m.rows[idx].name));
                return;
            }
            m.rows[idx].enabled = !m.rows[idx].enabled;
            // Turning something off that another choice needs would only fail
            // at validate time, so say so here and put it back.
            if !m.rows[idx].enabled {
                let name = m.rows[idx].name.clone();
                let deps = crate::backends::apache_modules::dependents_of(&name, &m.chosen());
                if !deps.is_empty() {
                    m.rows[idx].enabled = true;
                    m.error = Some(format!("{name} is required by {}", deps.join(", ")));
                    return;
                }
            }
            m.recompute_implied();
        }
        KeyCode::Backspace => {
            m.filter.pop();
            m.sel = 0;
        }
        KeyCode::Char(c) if c.is_ascii_alphanumeric() || c == '_' => {
            m.filter.push(c.to_ascii_lowercase());
            m.sel = 0;
        }
        _ => {}
    }
}

/// Persist the picker's selection and re-render. `ops` rolls the choice back
/// if httpd rejects the resulting config, so a bad pick can't strand a server.
fn submit_modules(app: &mut App) {
    let m = app.modules_modal.as_ref().unwrap();
    let name = m.server_name.clone();
    let chosen = m.chosen();
    if let Some(m) = app.modules_modal.as_mut() {
        m.busy = true;
    }
    match ops::set_apache_modules(&name, chosen) {
        Ok(change) => {
            app.modules_modal = None;
            let mut note = String::new();
            if !change.added.is_empty() {
                note.push_str(&format!(" +{}", change.added.join(" +")));
            }
            if !change.removed.is_empty() {
                note.push_str(&format!(" -{}", change.removed.join(" -")));
            }
            if note.is_empty() {
                app.message = format!("modules unchanged for '{name}'");
            } else {
                app.message = format!(
                    "✓ '{name}' modules:{note}{}",
                    if change.restarted {
                        " — restarted"
                    } else {
                        // Already rendered + validated; it just isn't running.
                        " — saved; start the server to load them"
                    }
                );
            }
            app.refresh();
        }
        Err(e) => {
            if let Some(m) = app.modules_modal.as_mut() {
                m.busy = false;
                m.error = Some(e.to_string());
            }
        }
    }
}

/// Open the global preferences modal (local TLD, sites root, default backend).
fn open_config_modal(app: &mut App) {
    let cfg = &app.config;
    let backend_idx = BACKENDS
        .iter()
        .position(|b| b.as_str() == cfg.default_backend)
        .unwrap_or(0);
    let tld = cfg.local_tlds.join(" ");
    app.config_modal = Some(ConfigModal {
        tld: tld.clone(),
        sites_root: cfg.sites_root.clone(),
        backend_idx,
        field: 0,
        error: None,
        orig_tld: tld,
    });
}

fn handle_config_key(app: &mut App, code: KeyCode) {
    let m = app.config_modal.as_mut().unwrap();
    match code {
        KeyCode::Esc => app.config_modal = None,
        KeyCode::Enter => submit_config(app),
        KeyCode::Tab | KeyCode::Down => m.field = (m.field + 1) % CONFIG_FIELDS,
        KeyCode::BackTab | KeyCode::Up => m.field = (m.field + CONFIG_FIELDS - 1) % CONFIG_FIELDS,
        KeyCode::Left if m.field == 2 => {
            m.backend_idx = (m.backend_idx + BACKENDS.len() - 1) % BACKENDS.len()
        }
        KeyCode::Right if m.field == 2 => m.backend_idx = (m.backend_idx + 1) % BACKENDS.len(),
        KeyCode::Backspace => match m.field {
            0 => {
                m.tld.pop();
            }
            1 => {
                m.sites_root.pop();
            }
            _ => {}
        },
        KeyCode::Char(c) => match m.field {
            // TLDs: DNS labels separated by space or comma (e.g. "test lan localhost").
            0 if c.is_ascii_alphanumeric() || c == '-' || c == ' ' || c == ',' => {
                m.tld.push(c.to_ascii_lowercase())
            }
            1 => m.sites_root.push(c),
            2 if c == ' ' => m.backend_idx = (m.backend_idx + 1) % BACKENDS.len(),
            _ => {}
        },
        _ => {}
    }
}

fn submit_config(app: &mut App) {
    let m = app.config_modal.as_ref().unwrap();
    let raw = m.tld.clone();
    let sites_root = m.sites_root.trim().to_string();
    let backend = BACKENDS[m.backend_idx];
    let orig_tld = m.orig_tld.clone();

    let set_err = |app: &mut App, msg: String| {
        if let Some(m) = app.config_modal.as_mut() {
            m.error = Some(msg);
        }
    };

    // Parse space/comma-separated TLDs, each a clean DNS label.
    let mut tlds = Vec::new();
    for tok in raw.split([' ', ',']).filter(|t| !t.is_empty()) {
        let t = tok.trim_matches('.').to_lowercase();
        if t.is_empty() {
            continue;
        }
        if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            set_err(
                app,
                format!("'{tok}' is not a valid TLD (letters/digits/hyphens)"),
            );
            return;
        }
        if !tlds.contains(&t) {
            tlds.push(t);
        }
    }
    if tlds.is_empty() {
        set_err(
            app,
            "Enter at least one TLD (e.g. test lan localhost)".into(),
        );
        return;
    }
    if sites_root.is_empty() {
        set_err(app, "Sites root is required".into());
        return;
    }

    let changed = tlds.join(" ") != orig_tld;
    let result = (|| -> anyhow::Result<()> {
        let mut cfg = load_config()?;
        cfg.local_tlds = tlds.clone();
        cfg.sites_root = sites_root.clone();
        cfg.default_backend = backend.as_str().to_string();
        save_config(&cfg)
    })();

    match result {
        Ok(()) => {
            app.config_modal = None;
            let list = tlds
                .iter()
                .map(|t| format!(".{t}"))
                .collect::<Vec<_>>()
                .join(" ");
            app.message = if changed {
                format!("✓ config saved — TLDs: {list}; press D to set up DNS")
            } else {
                "✓ config saved".into()
            };
            app.refresh();
        }
        Err(e) => set_err(app, e.to_string()),
    }
}

/// Open the per-backend Settings modal for the selected server.
fn open_settings(app: &mut App) {
    let Some(s) = app.state.servers.get(app.sel_server).cloned() else {
        return;
    };
    let defs = settings_defs(s.backend);
    if defs.is_empty() {
        app.message = format!("{} has no tunable settings yet", s.backend);
        return;
    }
    let values = defs
        .iter()
        .map(|d| s.setting(d.key, d.default).to_string())
        .collect();
    app.settings_modal = Some(SettingsModal {
        server_name: s.name,
        backend: s.backend,
        values,
        field: 0,
        error: None,
    });
}

fn handle_settings_key(app: &mut App, code: KeyCode) {
    let n = app
        .settings_modal
        .as_ref()
        .map(|m| m.values.len())
        .unwrap_or(0)
        .max(1);
    let m = app.settings_modal.as_mut().unwrap();
    match code {
        KeyCode::Esc => app.settings_modal = None,
        KeyCode::Enter => submit_settings(app),
        KeyCode::Tab | KeyCode::Down => m.field = (m.field + 1) % n,
        KeyCode::BackTab | KeyCode::Up => m.field = (m.field + n - 1) % n,
        KeyCode::Backspace => {
            if let Some(v) = m.values.get_mut(m.field) {
                v.pop();
            }
        }
        KeyCode::Char(c) => {
            if let Some(v) = m.values.get_mut(m.field) {
                v.push(c);
            }
        }
        _ => {}
    }
}

fn submit_settings(app: &mut App) {
    let m = app.settings_modal.as_ref().unwrap();
    let name = m.server_name.clone();
    let defs = settings_defs(m.backend);
    let values = m.values.clone();

    let result = (|| -> anyhow::Result<()> {
        let mut state = load_state()?;
        let srv = state
            .servers
            .iter_mut()
            .find(|s| s.name == name)
            .ok_or_else(|| anyhow::anyhow!("server '{name}' not found"))?;
        for (def, val) in defs.iter().zip(values.iter()) {
            let val = val.trim();
            // Store only non-default values to keep state minimal.
            if val.is_empty() || val == def.default {
                srv.settings.remove(def.key);
            } else {
                srv.settings.insert(def.key.to_string(), val.to_string());
            }
        }
        crate::state::save_state(&state)
    })();

    match result {
        Ok(()) => {
            app.settings_modal = None;
            app.message = format!("✓ saved settings for '{name}' — press 'r' to apply");
            app.refresh();
        }
        Err(e) => {
            if let Some(m) = app.settings_modal.as_mut() {
                m.error = Some(e.to_string());
            }
        }
    }
}

/// Open the per-version php.ini / OPcache / FPM settings modal.
fn open_php_settings(app: &mut App) {
    let Some(p) = app.state.php_versions.get(app.sel_php).cloned() else {
        return;
    };
    let values = php::php_settings_defs()
        .iter()
        .map(|d| p.setting(d.key, d.default).to_string())
        .collect();
    app.php_settings = Some(PhpSettingsModal {
        version: p.version,
        values,
        field: 0,
        error: None,
    });
}

fn handle_php_settings_key(app: &mut App, code: KeyCode) {
    let n = php::php_settings_defs().len().max(1);
    let m = app.php_settings.as_mut().unwrap();
    match code {
        KeyCode::Esc => app.php_settings = None,
        KeyCode::Enter => submit_php_settings(app),
        KeyCode::Tab | KeyCode::Down => m.field = (m.field + 1) % n,
        KeyCode::BackTab | KeyCode::Up => m.field = (m.field + n - 1) % n,
        KeyCode::Backspace => {
            if let Some(v) = m.values.get_mut(m.field) {
                v.pop();
            }
        }
        KeyCode::Char(c) => {
            if let Some(v) = m.values.get_mut(m.field) {
                v.push(c);
            }
        }
        _ => {}
    }
}

fn submit_php_settings(app: &mut App) {
    let m = app.php_settings.as_ref().unwrap();
    let version = m.version.clone();
    let values = m.values.clone();
    let defs = php::php_settings_defs();

    let result = (|| -> Result<()> {
        let mut state = load_state()?;
        let php_rec = state
            .php_versions
            .iter_mut()
            .find(|p| p.version == version)
            .ok_or_else(|| anyhow::anyhow!("PHP {version} not found"))?;
        for (def, val) in defs.iter().zip(values.iter()) {
            let val = val.trim();
            // Store only non-default values to keep state minimal.
            if val.is_empty() || val == def.default {
                php_rec.settings.remove(def.key);
            } else {
                php_rec
                    .settings
                    .insert(def.key.to_string(), val.to_string());
            }
        }
        let record = php_rec.clone();
        crate::state::save_state(&state)?;
        let brew = Brew::detect()?;
        php::ensure_fpm_running(&brew, &record)
    })();

    match result {
        Ok(()) => {
            app.php_settings = None;
            app.message = format!("✓ saved PHP {version} settings (FPM restarted)");
            app.refresh();
        }
        Err(e) => {
            if let Some(m) = app.php_settings.as_mut() {
                m.error = Some(e.to_string());
            }
        }
    }
}

/// Cycle Xdebug off → debug → profile for the selected version. If enabling
/// needs a pecl install, defer to the suspended runner so output is visible.
fn toggle_xdebug(app: &mut App) {
    let Some(p) = app.state.php_versions.get(app.sel_php).cloned() else {
        return;
    };
    let next = p.xdebug.next();
    // Enabling for the first time may require building Xdebug — do it suspended.
    if !next.is_off() && ops::xdebug_needs_install(&p.version) {
        let change = ("xdebug.mode".to_string(), next.as_str().to_string());
        app.pending_xdebug = Some((p.version.clone(), vec![change]));
        app.message = format!("installing Xdebug for PHP {}…", p.version);
    } else {
        let r = ops::set_xdebug(&p.version, next)
            .map(|_| format!("PHP {} Xdebug {}", p.version, next.as_str()));
        app.act("xdebug", r);
    }
}

/// Open the Xdebug options modal for the selected PHP version.
fn open_xdebug_modal(app: &mut App) {
    let Some(p) = app.state.php_versions.get(app.sel_php).cloned() else {
        return;
    };
    let values = php::xdebug_settings_defs()
        .iter()
        .map(|d| php::xdebug_setting(&p, d))
        .collect();
    app.xdebug_modal = Some(XdebugModal {
        version: p.version,
        values,
        field: 0,
        error: None,
    });
}

fn handle_xdebug_key(app: &mut App, code: KeyCode) {
    let defs = php::xdebug_settings_defs();
    let n = defs.len();
    let m = app.xdebug_modal.as_mut().unwrap();
    let choices = defs[m.field].choices;
    // Step a choice field through its options, wrapping at either end.
    let cycle = |m: &mut XdebugModal, step: isize| {
        let len = choices.len() as isize;
        let cur = choices
            .iter()
            .position(|c| *c == m.values[m.field])
            .unwrap_or(0) as isize;
        m.values[m.field] = choices[(cur + step).rem_euclid(len) as usize].to_string();
    };
    match code {
        KeyCode::Esc => app.xdebug_modal = None,
        KeyCode::Enter => submit_xdebug(app),
        KeyCode::Tab | KeyCode::Down => m.field = (m.field + 1) % n,
        KeyCode::BackTab | KeyCode::Up => m.field = (m.field + n - 1) % n,
        KeyCode::Right | KeyCode::Char(' ') if !choices.is_empty() => cycle(m, 1),
        KeyCode::Left if !choices.is_empty() => cycle(m, -1),
        KeyCode::Backspace if choices.is_empty() => {
            m.values[m.field].pop();
        }
        KeyCode::Char(c) if choices.is_empty() && !c.is_whitespace() => {
            m.values[m.field].push(c);
        }
        _ => {}
    }
}

/// Save the Xdebug modal: validate every field in place, then apply — via the
/// suspended runner when turning Xdebug on needs a pecl build first.
fn submit_xdebug(app: &mut App) {
    let m = app.xdebug_modal.as_mut().unwrap();
    let defs = php::xdebug_settings_defs();
    let mut changes = Vec::new();
    for (i, (def, val)) in defs.iter().zip(m.values.iter()).enumerate() {
        if let Err(e) = php::normalize_xdebug_setting(def.key, val) {
            m.field = i;
            m.error = Some(e.to_string());
            return;
        }
        changes.push((def.key.to_string(), val.clone()));
    }
    let version = m.version.clone();
    let enabling = changes
        .iter()
        .any(|(k, v)| k == "xdebug.mode" && v != XdebugMode::Off.as_str());
    if enabling && ops::xdebug_needs_install(&version) {
        app.xdebug_modal = None;
        app.pending_xdebug = Some((version.clone(), changes));
        app.message = format!("installing Xdebug for PHP {version}…");
        return;
    }
    match ops::configure_xdebug(&version, &changes) {
        Ok(mode) => {
            app.xdebug_modal = None;
            app.message = format!("✓ PHP {version} Xdebug {} (FPM restarted)", mode.as_str());
            app.refresh();
        }
        Err(e) => {
            if let Some(m) = app.xdebug_modal.as_mut() {
                m.error = Some(e.to_string());
            }
        }
    }
}

fn restart_selected_fpm(app: &mut App) {
    if let Some(ver) = app.selected_php_version() {
        let r = ops::restart_fpm(&ver).map(|_| format!("restarted PHP {ver} FPM"));
        app.act("php restart", r);
    }
}

/// Start the selected server. If its backend's brew formula isn't installed yet,
/// defer to the suspended runner so the (slow) install output is visible.
/// Format a successful start, prefixing any brew-services handoff note so the
/// user sees that reeve stopped a conflicting Homebrew copy.
fn fmt_started(label: &str, out: ops::Started) -> String {
    let pre = out.handoff.map(|n| format!("{n}; ")).unwrap_or_default();
    format!("{pre}started {label} — {}", out.status.as_str())
}

fn start_selected_server(app: &mut App) {
    let Some(name) = app.selected_server_name() else {
        return;
    };
    let installed = app
        .state
        .get_server(&name)
        .map(|s| crate::backends::backend_for(s.backend).formula())
        .and_then(|formula| Brew::detect().ok().map(|brew| brew.is_installed(formula)))
        .unwrap_or(false);
    if installed {
        let r = ops::start_server(&name).map(|o| fmt_started(&format!("'{name}'"), o));
        app.act("start", r);
    } else {
        app.pending_server = Some(name);
        app.message = "installing web server backend…".into();
    }
}

/// Start the selected service. If its brew formula isn't installed yet, defer to
/// the suspended runner so the (slow) install output is visible.
fn start_selected_service(app: &mut App) {
    let Some(kind) = app.selected_service() else {
        return;
    };
    let installed = Brew::detect()
        .map(|b| crate::services::is_installed(&b, kind))
        .unwrap_or(false);
    if installed {
        let r = ops::start_service(kind).map(|o| fmt_started(&format!("'{kind}'"), o));
        app.act("start", r);
    } else {
        app.pending_service = Some(kind);
        app.message = format!("installing {kind}…");
    }
}

/// Pick a service kind to add, then queue its (possibly slow) start.
fn handle_service_picker_key(app: &mut App, code: KeyCode) {
    let kinds = crate::state::ServiceKind::all();
    let m = app.service_picker.as_mut().unwrap();
    match code {
        KeyCode::Esc => app.service_picker = None,
        KeyCode::Up | KeyCode::Char('k') => m.sel = (m.sel + kinds.len() - 1) % kinds.len(),
        KeyCode::Down | KeyCode::Char('j') => m.sel = (m.sel + 1) % kinds.len(),
        KeyCode::Enter => {
            let kind = kinds[m.sel];
            app.service_picker = None;
            // Register, then start (the start path installs if needed).
            if let Err(e) = ops::add_service(kind) {
                app.message = format!("✗ add service: {e}");
                return;
            }
            let installed = Brew::detect()
                .map(|b| crate::services::is_installed(&b, kind))
                .unwrap_or(false);
            if installed {
                let r = ops::start_service(kind).map(|o| fmt_started(&format!("'{kind}'"), o));
                app.act("start", r);
            } else {
                app.pending_service = Some(kind);
                app.message = format!("installing {kind}…");
            }
        }
        _ => {}
    }
}

/// Open the port editor for the selected service (mailpit's SMTP port is the
/// usual reason: another mail catcher already owns :1025).
fn open_service_ports(app: &mut App) {
    let Some(inst) = app.state.services.get(app.sel_service).cloned() else {
        return;
    };
    let values = crate::services::port_defs(inst.kind)
        .iter()
        .map(|d| inst.port(d.key, d.default).to_string())
        .collect();
    app.service_ports = Some(ServicePortsModal {
        kind: inst.kind,
        values,
        field: 0,
        error: None,
    });
}

fn handle_service_ports_key(app: &mut App, code: KeyCode) {
    let n = app
        .service_ports
        .as_ref()
        .map(|m| m.values.len())
        .unwrap_or(0)
        .max(1);
    let m = app.service_ports.as_mut().unwrap();
    match code {
        KeyCode::Esc => app.service_ports = None,
        KeyCode::Enter => submit_service_ports(app),
        KeyCode::Tab | KeyCode::Down => m.field = (m.field + 1) % n,
        KeyCode::BackTab | KeyCode::Up => m.field = (m.field + n - 1) % n,
        KeyCode::Backspace => {
            if let Some(v) = m.values.get_mut(m.field) {
                v.pop();
            }
        }
        // Ports are digits only.
        KeyCode::Char(c) if c.is_ascii_digit() => {
            if let Some(v) = m.values.get_mut(m.field) {
                v.push(c);
            }
        }
        _ => {}
    }
}

fn submit_service_ports(app: &mut App) {
    let m = app.service_ports.as_ref().unwrap();
    let kind = m.kind;
    let values = m.values.clone();
    let defs = crate::services::port_defs(kind);

    let result = (|| -> Result<(String, ops::PortChange)> {
        // Parse every field before touching state, so a typo in the second
        // port doesn't leave the first one half-applied.
        let mut pairs = Vec::new();
        for (def, val) in defs.iter().zip(values.iter()) {
            let port: u16 = val
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("{}: '{val}' is not a port number", def.label))?;
            pairs.push((def.key, port));
        }
        let (inst, outcome) = ops::set_service_ports(kind, &pairs)?;
        Ok((crate::services::ports_summary(&inst), outcome))
    })();

    match result {
        Ok((summary, outcome)) => {
            app.service_ports = None;
            app.message = match outcome {
                ops::PortChange::Restarted => format!("✓ {kind} restarted on {summary}"),
                ops::PortChange::OnNextStart => {
                    format!("✓ {kind} set to {summary} — press enter to start it")
                }
                ops::PortChange::Unchanged => format!("{kind} already on {summary}"),
            };
            app.refresh();
        }
        Err(e) => {
            if let Some(m) = app.service_ports.as_mut() {
                m.error = Some(e.to_string());
            }
        }
    }
}

fn handle_php_install_key(app: &mut App, code: KeyCode) {
    let m = app.php_install.as_mut().unwrap();
    match code {
        KeyCode::Esc => app.php_install = None,
        KeyCode::Enter => {
            let ver = m.version.trim().to_string();
            if ver.is_empty() {
                m.error = Some("Enter a version, e.g. 8.3".into());
            } else if app.state.php_versions.iter().any(|p| p.version == ver) {
                m.error = Some(format!("PHP {ver} is already managed"));
            } else {
                // Defer to run_loop, which suspends the TUI to show brew output.
                app.php_install = None;
                app.pending_install = Some(ver);
            }
        }
        KeyCode::Backspace => {
            m.version.pop();
        }
        // Versions are digits and dots.
        KeyCode::Char(c) if c.is_ascii_digit() || c == '.' => m.version.push(c),
        _ => {}
    }
}

fn handle_php_confirm_key(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            if let Some(ver) = app.confirm_remove_php.take() {
                let r = ops::remove_php(&ver).map(|_| format!("removed PHP {ver}"));
                app.act("remove php", r);
            }
        }
        _ => app.confirm_remove_php = None,
    }
}

fn handle_confirm_key(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            if let Some(name) = app.confirm_remove.take() {
                let r = remove_vhost(&name).map(|_| format!("removed vhost '{name}'"));
                app.act("remove", r);
            }
        }
        _ => app.confirm_remove = None,
    }
}

/// Remove a vhost from state by host name.
fn remove_vhost(name: &str) -> Result<()> {
    let mut state = load_state()?;
    let before = state.vhosts.len();
    state.vhosts.retain(|v| v.server_name != name);
    if state.vhosts.len() == before {
        anyhow::bail!("vhost '{name}' not found");
    }
    crate::state::save_state(&state)?;
    // Auto-apply so the removed vhost stops being served right away.
    apply_all()?;
    Ok(())
}

/// Test helper: force the wizard open (on the Doc root field) for a snapshot.
fn open_wizard_for_snapshot(app: &mut App) {
    open_wizard(app);
    if let Some(w) = app.wizard.as_mut() {
        w.field = FIELD_DOCROOT;
    }
}

/// Open the new-vhost wizard, or explain what's missing.
fn open_wizard(app: &mut App) {
    if app.state.php_versions.is_empty() {
        app.message = "Install a PHP version first: `reeve php install 8.3`".into();
        return;
    }
    if app.state.servers.is_empty() {
        app.message = "Add a server first: `reeve server add caddy`".into();
        return;
    }
    // Pre-seed the doc root with the sites root (trailing slash) so the
    // autocomplete dropdown immediately lists projects there.
    let sites_root = format!("{}/", app.config.sites_root.trim_end_matches('/'));
    app.wizard = Some(VhostWizard {
        server_name: String::new(),
        docroot: sites_root,
        php_idx: app.sel_php.min(app.state.php_versions.len() - 1),
        server_idx: app.sel_server.min(app.state.servers.len() - 1),
        ssl: false,
        field: 0,
        error: None,
        editing: None,
        dropdown_open: true,
        path_sel: None,
        preset: Framework::Generic,
        proxy: String::new(),
    });
}

/// Open the wizard pre-filled to edit the selected vhost.
fn open_edit_wizard(app: &mut App) {
    let Some(v) = app.state.vhosts.get(app.sel_vhost).cloned() else {
        return;
    };
    let php_idx = app
        .state
        .php_versions
        .iter()
        .position(|p| p.version == v.php_version)
        .unwrap_or(0);
    let server_idx = app
        .state
        .servers
        .iter()
        .position(|s| s.name == v.server)
        .unwrap_or(0);
    app.wizard = Some(VhostWizard {
        server_name: v.server_name.clone(),
        docroot: v.docroot,
        php_idx,
        server_idx,
        ssl: v.ssl,
        field: 0,
        error: None,
        editing: Some(v.server_name),
        dropdown_open: true,
        path_sel: None,
        preset: v.preset,
        proxy: v.proxy_target.unwrap_or_default(),
    });
}

/// The Doc root field index in the wizard.
const FIELD_DOCROOT: usize = 1;

fn handle_wizard_key(app: &mut App, code: KeyCode) {
    let php_len = app.state.php_versions.len();
    let srv_len = app.state.servers.len();
    let w = app.wizard.as_mut().unwrap();

    // ── Doc root with the dropdown OPEN: arrows navigate the list, Esc closes
    // just the dropdown, Tab/Shift-Tab still move fields (reliable escape).
    if w.dropdown_active() {
        let count = w.path_suggestions().len();
        match code {
            KeyCode::Esc => {
                w.dropdown_open = false;
                w.path_sel = None;
            }
            KeyCode::Down if count > 0 => {
                w.path_sel = Some(match w.path_sel {
                    None => 0,
                    Some(i) => (i + 1).min(count - 1),
                });
            }
            KeyCode::Up => match w.path_sel {
                Some(i) if i > 0 => w.path_sel = Some(i - 1),
                _ => w.path_sel = None,
            },
            KeyCode::Enter | KeyCode::Right => commit_highlighted_path(w),
            KeyCode::Tab => tab_complete_path(w),
            KeyCode::BackTab => w.prev_field(),
            KeyCode::Backspace => {
                w.docroot.pop();
                w.path_sel = None;
            }
            KeyCode::Char(c) => {
                w.docroot.push(c);
                w.path_sel = None;
            }
            _ => {}
        }
        return;
    }

    // ── All other fields (and Doc root with a dismissed dropdown).
    match code {
        KeyCode::Esc => app.wizard = None,
        KeyCode::Enter => submit_wizard(app),
        KeyCode::Tab | KeyCode::Down => w.next_field(),
        KeyCode::BackTab | KeyCode::Up => w.prev_field(),
        KeyCode::Left => wizard_adjust(w, php_len, srv_len, false),
        KeyCode::Right => wizard_adjust(w, php_len, srv_len, true),
        KeyCode::Backspace => match w.field {
            0 => {
                w.server_name.pop();
            }
            FIELD_DOCROOT => {
                // Typing on a dismissed dropdown reopens it.
                w.docroot.pop();
                w.dropdown_open = true;
            }
            FIELD_PROXY => {
                w.proxy.pop();
            }
            _ => {}
        },
        KeyCode::Char(' ') => match w.field {
            0 => w.server_name.push(' '),
            2 | 3 | 5 => wizard_adjust(w, php_len, srv_len, true),
            4 => w.ssl = !w.ssl,
            _ => {}
        },
        KeyCode::Char(c) => match w.field {
            0 => w.server_name.push(c),
            FIELD_DOCROOT => {
                w.docroot.push(c);
                w.dropdown_open = true;
            }
            FIELD_PROXY => w.proxy.push(c),
            _ => {}
        },
        _ => {}
    }
}

/// Commit the highlighted dropdown entry (or the first directory if none is
/// highlighted) into `docroot`, keeping the dropdown open on the new listing.
fn commit_highlighted_path(w: &mut VhostWizard) {
    let sugg = w.path_suggestions();
    let entry = w
        .path_sel
        .and_then(|i| sugg.get(i))
        .or_else(|| sugg.iter().find(|e| e.is_dir));
    if let Some(e) = entry {
        w.docroot = pathpick::commit_entry(&w.docroot, e);
        w.path_sel = None;
    }
}

/// Shell-style Tab completion for the Doc root field.
fn tab_complete_path(w: &mut VhostWizard) {
    let all = pathpick::read_dir_filtered(&w.docroot, usize::MAX);
    if all.is_empty() {
        // Nothing to complete — advance to the next field.
        w.next_field();
        return;
    }
    if all.len() == 1 {
        w.docroot = pathpick::commit_entry(&w.docroot, &all[0]);
        return;
    }
    let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
    let lcp = pathpick::longest_common_prefix(&names);
    let (dir, prefix) = pathpick::split_path(&w.docroot);
    if lcp.chars().count() > prefix.chars().count() {
        // Extend to the common prefix and stay so the user can keep narrowing.
        w.docroot = format!("{dir}{lcp}");
    } else {
        // Already at the common prefix — nothing more to complete, so move on
        // instead of trapping the user on the field.
        w.next_field();
    }
}

/// Cycle the choice/toggle fields (PHP, Server, SSL).
fn wizard_adjust(w: &mut VhostWizard, php_len: usize, srv_len: usize, forward: bool) {
    let step = |i: usize, len: usize| {
        if len == 0 {
            0
        } else if forward {
            (i + 1) % len
        } else {
            (i + len - 1) % len
        }
    };
    match w.field {
        2 => w.php_idx = step(w.php_idx, php_len),
        3 => w.server_idx = step(w.server_idx, srv_len),
        4 => w.ssl = !w.ssl,
        5 => {
            let all = Framework::all();
            let cur = all.iter().position(|f| *f == w.preset).unwrap_or(0);
            w.preset = all[step(cur, all.len())];
        }
        _ => {}
    }
}

fn submit_wizard(app: &mut App) {
    let w = app.wizard.as_ref().unwrap();
    let name = w.server_name.trim().to_string();
    let php = app
        .state
        .php_versions
        .get(w.php_idx)
        .map(|p| p.version.clone());
    let server = app.state.servers.get(w.server_idx).map(|s| s.name.clone());
    let ssl = w.ssl;
    let preset = w.preset;
    let proxy = w.proxy.trim().to_string();
    let is_proxy = !proxy.is_empty();
    let is_editing = w.editing.is_some();
    let raw_root = w.docroot.trim();
    let sites_root = app.config.sites_root.trim_end_matches('/');
    let docroot = if raw_root.is_empty() {
        format!("{sites_root}/{name}")
    } else if !is_editing && raw_root.trim_end_matches('/') == sites_root {
        // New vhost left at the untouched default root: scaffold a per-host
        // folder, e.g. ~/Sites/ + app.test → ~/Sites/app.test.
        format!("{sites_root}/{name}")
    } else {
        // Respect the chosen directory verbatim. A trailing slash (the path
        // dropdown adds one when you enter a folder) must not silently append
        // the host — that's what broke several hosts sharing one docroot.
        raw_root.trim_end_matches('/').to_string()
    };

    let set_err = |app: &mut App, msg: String| {
        if let Some(w) = app.wizard.as_mut() {
            w.error = Some(msg);
        }
    };

    if name.is_empty() {
        set_err(app, "Hostname is required".into());
        return;
    }
    let Some(server) = server else {
        set_err(app, "Pick a server".into());
        return;
    };
    // A proxy vhost doesn't serve PHP; only normal vhosts need a version.
    let php = if is_proxy {
        String::new()
    } else {
        match php {
            Some(p) => p,
            None => {
                set_err(app, "Pick a PHP version".into());
                return;
            }
        }
    };
    let proxy_target = if is_proxy { Some(proxy.clone()) } else { None };

    let editing = app.wizard.as_ref().and_then(|w| w.editing.clone());

    let result = (|| -> anyhow::Result<()> {
        let mut state = load_state()?;
        // Editing replaces the original (handles renames too).
        if let Some(orig) = &editing {
            state.vhosts.retain(|v| &v.server_name != orig);
        }
        state.add_vhost(crate::state::Vhost {
            server_name: name.clone(),
            server: server.clone(),
            docroot: docroot.clone(),
            php_version: php.clone(),
            ssl,
            preset,
            proxy_target,
        })?;
        crate::state::save_state(&state)
    })();

    match result {
        Ok(()) => {
            app.wizard = None;
            let verb = if editing.is_some() {
                "updated"
            } else {
                "created"
            };
            let how = if is_proxy {
                format!("→ proxy {proxy}")
            } else {
                format!("PHP {php}")
            };
            // Auto-apply: re-render + restart the running servers so the change
            // takes effect immediately, instead of asking the user to do it.
            let tail = match apply_all() {
                Ok(msg) => format!("— {msg}"),
                Err(e) => format!("— saved, but apply failed: {e}"),
            };
            app.message = format!("✓ {verb} vhost '{name}' on '{server}' ({how}) {tail}");
            app.refresh();
        }
        Err(e) => set_err(app, e.to_string()),
    }
}

/// Re-render + restart every enabled server, and re-render the stopped ones so
/// their config is current whenever they are started. Returns the status line to
/// show: a stopped server that has sites is why those sites refuse connections,
/// so it gets named rather than silently skipped.
fn apply_all() -> Result<String> {
    let state = load_state()?;
    let mut n = 0;
    let mut idle: Vec<&str> = Vec::new();
    // Keep going past a server that fails so the rest still get applied.
    let mut failed: Vec<String> = Vec::new();
    for server in &state.servers {
        let r = if server.enabled {
            ops::restart_server(&server.name).map(|_| n += 1)
        } else {
            ops::render_server(server).map(|_| {
                if !crate::park::effective_vhosts_for(&state, &server.name).is_empty() {
                    idle.push(&server.name);
                }
            })
        };
        if let Err(e) = r {
            failed.push(format!("{}: {e}", server.name));
        }
    }
    if !failed.is_empty() {
        anyhow::bail!("applied {n} server(s); not applied — {}", failed.join("; "));
    }
    Ok(if idle.is_empty() {
        format!("applied {n} server(s)")
    } else {
        format!(
            "applied {n} server(s) — {} stopped, its sites won't answer until you start it (enter)",
            idle.join(", ")
        )
    })
}

/// Suspend the TUI, run a (slow) PHP install with visible brew output, wait for
/// a keypress, then resume the dashboard.
fn run_install_suspended(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    version: &str,
) -> Result<()> {
    restore_terminal(terminal)?;
    println!("\n── Installing PHP {version} (this can take a few minutes) ──\n");
    let result = ops::install_php(version);
    match &result {
        Ok(()) => println!("\n✓ PHP {version} installed. Press any key to return…"),
        Err(e) => println!("\n✗ install failed: {e}\nPress any key to return…"),
    }
    // Wait for a keypress so the output stays readable.
    let _ = enable_raw_mode();
    loop {
        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }
    let _ = disable_raw_mode();
    *terminal = setup_terminal()?;
    app.message = match result {
        Ok(()) => format!("✓ installed PHP {version}"),
        Err(e) => format!("✗ install PHP {version}: {e}"),
    };
    app.refresh();
    Ok(())
}

/// Suspend the TUI to pin a version Homebrew unpinned, showing brew's output —
/// this installs a real keg, so it takes as long as any other PHP install.
fn run_pin_suspended(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    version: &str,
) -> Result<()> {
    restore_terminal(terminal)?;
    println!("\n── Repairing PHP {version} (this can take a few minutes) ──\n");
    let result = ops::pin_php(version);
    match &result {
        Ok(php::Healed::Pinned) => {
            println!("\n✓ PHP {version} pinned to php@{version}. Press any key to return…")
        }
        Ok(php::Healed::Adopted { actual }) => println!(
            "\n✓ PHP {version} adopted from Homebrew's unversioned `php` keg ({actual}).\n\
             No php@{version} formula exists while {version} is current; reeve will flag it\n\
             the moment that keg moves on. Press any key to return…"
        ),
        Err(e) => println!("\n✗ repair failed: {e}\nPress any key to return…"),
    }
    let _ = enable_raw_mode();
    loop {
        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }
    let _ = disable_raw_mode();
    *terminal = setup_terminal()?;
    app.message = match result {
        Ok(php::Healed::Pinned) => format!("✓ pinned PHP {version} to php@{version}"),
        Ok(php::Healed::Adopted { actual }) => {
            format!("✓ PHP {version} adopted from the unversioned `php` keg ({actual})")
        }
        Err(e) => format!("✗ repair PHP {version}: {e}"),
    };
    app.refresh();
    Ok(())
}

/// Suspend the TUI, run a (slow) pecl add/remove with visible output, wait for
/// a keypress, then resume the dashboard.
fn run_ext_suspended(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    pe: PendingExt,
) -> Result<()> {
    restore_terminal(terminal)?;
    let (verb, name) = match &pe.action {
        ExtAction::Add(n) => ("Installing", n.clone()),
        ExtAction::Remove(n) => ("Removing", n.clone()),
    };
    println!("\n── {verb} {name} for PHP {} ──\n", pe.version);
    let result = run_ext_op(&pe);
    match &result {
        Ok(msg) => println!("\n✓ {msg}. Press any key to return…"),
        Err(e) => println!("\n✗ {e}\nPress any key to return…"),
    }
    let _ = enable_raw_mode();
    loop {
        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }
    let _ = disable_raw_mode();
    *terminal = setup_terminal()?;
    app.message = match result {
        Ok(msg) => format!("✓ {msg}"),
        Err(e) => format!("✗ {e}"),
    };
    app.refresh();
    Ok(())
}

/// Suspend the TUI, enable Xdebug (building it via pecl if needed) with visible
/// output, wait for a keypress, then resume the dashboard.
fn run_xdebug_suspended(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    version: &str,
    changes: &[(String, String)],
) -> Result<()> {
    restore_terminal(terminal)?;
    println!("\n── Enabling Xdebug for PHP {version} ──\n");
    let result = ops::configure_xdebug(version, changes);
    match &result {
        Ok(mode) => {
            let mode = *mode;
            println!("\n✓ Xdebug {} for PHP {version}.", mode.as_str());
            if mode == XdebugMode::Debug {
                println!(
                    "  Sessions start on demand: use an IDE debug run configuration, a browser\n  \
                     extension, or add ?XDEBUG_SESSION=1 to the URL."
                );
            }
            println!("\nPress any key to return…");
        }
        Err(e) => println!("\n✗ {e}\nPress any key to return…"),
    }
    let _ = enable_raw_mode();
    loop {
        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }
    let _ = disable_raw_mode();
    *terminal = setup_terminal()?;
    app.message = match result {
        Ok(mode) => format!("✓ PHP {version} Xdebug {}", mode.as_str()),
        Err(e) => format!("✗ xdebug: {e}"),
    };
    app.refresh();
    Ok(())
}

/// Suspend the TUI, install the backend (if needed) + start a server with
/// visible output, wait for a keypress, then resume the dashboard.
fn run_server_start_suspended(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    name: &str,
) -> Result<()> {
    restore_terminal(terminal)?;
    println!("\n── Installing backend + starting '{name}' ──\n");
    let result = ops::start_server(name);
    match &result {
        Ok(o) => {
            if let Some(note) = &o.handoff {
                println!("  ↪ {note}");
            }
            println!(
                "\n✓ '{name}' — {}. Press any key to return…",
                o.status.as_str()
            );
        }
        Err(e) => println!("\n✗ {e}\nPress any key to return…"),
    }
    let _ = enable_raw_mode();
    loop {
        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }
    let _ = disable_raw_mode();
    *terminal = setup_terminal()?;
    app.message = match result {
        Ok(o) => format!("✓ {}", fmt_started(&format!("'{name}'"), o)),
        Err(e) => format!("✗ {name}: {e}"),
    };
    app.refresh();
    Ok(())
}

/// Run DNS setup, escalating for the root resolver write. With a native GUI
/// admin dialog available it runs in place — the dialog floats over the
/// dashboard. Without one (over SSH, or on Linux) escalation is an interactive
/// terminal `sudo`, so we suspend the dashboard the same way the other
/// privileged ops do, letting the password prompt show, then resume.
fn run_dns_setup(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    let tlds = app.config.local_tlds.clone();
    let list = tlds
        .iter()
        .map(|t| format!("*.{t}"))
        .collect::<Vec<_>>()
        .join(", ");
    let run = || {
        Brew::detect()
            .and_then(|brew| crate::dns::setup(&brew, &tlds))
            .map(|ok| {
                if ok {
                    format!("{list} now resolve system-wide")
                } else {
                    "dnsmasq running but the system resolver isn't fully set".to_string()
                }
            })
    };

    // GUI dialog path: the auth prompt floats over the alternate screen, so no
    // need to leave it — just force a clean repaint afterward.
    if crate::dns::gui_escalation_available() {
        let r = run();
        app.act("dns setup", r);
        app.force_clear = true;
        return Ok(());
    }

    // No GUI dialog: suspend so the interactive sudo password prompt is visible.
    restore_terminal(terminal)?;
    println!("\n── Setting up DNS for {list} ──");
    println!(
        "Admin access is needed to write the system resolver — enter your password if prompted.\n"
    );
    let result = run();
    match &result {
        Ok(msg) => println!("\n✓ {msg}. Press any key to return…"),
        Err(e) => println!("\n✗ {e}\nPress any key to return…"),
    }
    let _ = enable_raw_mode();
    loop {
        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }
    let _ = disable_raw_mode();
    *terminal = setup_terminal()?;
    app.act("dns setup", result);
    Ok(())
}

/// Suspend the TUI, install (if needed) + start a service with visible output,
/// wait for a keypress, then resume the dashboard.
fn run_service_start_suspended(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    kind: crate::state::ServiceKind,
) -> Result<()> {
    restore_terminal(terminal)?;
    println!("\n── Installing + starting {kind} ──\n");
    let result = ops::start_service(kind);
    match &result {
        Ok(o) => {
            if let Some(note) = &o.handoff {
                println!("  ↪ {note}");
            }
            println!(
                "\n✓ {kind} — {}. Press any key to return…",
                o.status.as_str()
            );
        }
        Err(e) => println!("\n✗ {e}\nPress any key to return…"),
    }
    let _ = enable_raw_mode();
    loop {
        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }
    let _ = disable_raw_mode();
    *terminal = setup_terminal()?;
    app.message = match result {
        Ok(o) => format!("✓ {}", fmt_started(&format!("'{kind}'"), o)),
        Err(e) => format!("✗ {kind}: {e}"),
    };
    app.refresh();
    Ok(())
}

/// The actual pecl call + FPM restart for a queued extension op.
fn run_ext_op(pe: &PendingExt) -> Result<String> {
    let brew = Brew::detect()?;
    match &pe.action {
        ExtAction::Add(name) => {
            php::extensions::add(&brew, &pe.version, name)?;
            ops::restart_fpm(&pe.version)?;
            Ok(format!(
                "{name} installed for PHP {} (FPM restarted)",
                pe.version
            ))
        }
        ExtAction::Remove(name) => {
            php::extensions::remove(&brew, &pe.version, name)?;
            ops::restart_fpm(&pe.version)?;
            Ok(format!(
                "{name} removed from PHP {} (FPM restarted)",
                pe.version
            ))
        }
    }
}

/// Stamp the URL regions recorded during the last render as OSC 8 hyperlinks.
///
/// ratatui's diff-based draw owns the cell grid and has no concept of OSC 8, so
/// we write the escapes directly to the backend afterwards: for each region we
/// reposition the cursor, reproduce the row's styling, then print the link text
/// wrapped in `ESC]8;;URL ST … ESC]8;; ST`. We re-stamp every frame; if a later
/// draw repaints those cells (scroll, selection move) it clears the link, but
/// the next post-draw pass restores it. Cursor is saved/restored so we don't
/// disturb ratatui's position. Skipped while a modal is open (it would cover the
/// panels, and stamping links onto a modal would be wrong).
fn emit_hyperlinks(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &App) -> Result<()> {
    if app.modal_open() {
        app.links.borrow_mut().clear();
        return Ok(());
    }
    let links = app.links.borrow();
    if links.is_empty() {
        return Ok(());
    }
    let mut out = String::new();
    out.push_str("\x1b7"); // save cursor (DECSC)
    for link in links.iter() {
        // Cursor position is 1-based: ESC[<row>;<col>H.
        out.push_str(&format!("\x1b[{};{}H", link.y + 1, link.x + 1));
        // Match what ratatui drew: cyan + underline, plus the row's emphasis.
        let mut sgr = String::from("0;36;4"); // reset; fg cyan; underline
        if link.reversed {
            sgr.push_str(";7");
        }
        if link.bold {
            sgr.push_str(";1");
        }
        out.push_str(&format!("\x1b[{sgr}m"));
        // OSC 8 open, link text, OSC 8 close, then reset attributes.
        out.push_str(&format!("\x1b]8;;{}\x1b\\", link.url));
        out.push_str(&link.text);
        out.push_str("\x1b]8;;\x1b\\\x1b[0m");
    }
    out.push_str("\x1b8"); // restore cursor (DECRC)
    let backend = terminal.backend_mut();
    backend.write_all(out.as_bytes())?;
    backend.flush()?;
    Ok(())
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}
