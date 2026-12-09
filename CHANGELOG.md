# Changelog

All notable changes to reeve are documented here.

## 1.2.0

### Fixed
- **`reeve php ext add` handles extensions that ship with PHP.** Extensions such as `intl`, `gmp` and `sodium` live in php-src, not on PECL, so `reeve php ext add 8.4 intl` sent them to pecl, which either couldn't find a keg-only library (`Package 'icu-uc' not found`) or built a PHP 5 era package that can't compile against PHP 8. reeve now enables a module the PHP formula already ships (shivammathur/php builds `intl` and `opcache` that way), and otherwise builds the extension from the php-src release matching the installed PHP, pointing configure at keg-only libraries such as `icu4c` and `libpq`. One that has left php-src (`imap` and `pspell` in 8.4) still goes to PECL. Tested on PHP 7.4, 8.3, 8.4, 8.5 and 8.6.
- **Built extensions survive `brew upgrade`.** `php-config` installs extensions inside the keg's Cellar folder, which an upgrade replaces. Homebrew core's `php` links that folder to the shared `lib/php/pecl`, but some taps' formulae don't. reeve now adds the link when it's missing, on install and whenever it starts a version's FPM, and enables extensions by an absolute path, so they load even for a PHP with no php.ini.
- **`reeve doctor` reports extensions PHP can't load.** An extension whose library changed underneath it (a new `icu4c` under `intl`) or whose folder went away is named, with the command that rebuilds it. Modules the formula ships but doesn't load are reported too. On a Mac where shivammathur/php's post-install never ran, that includes OPcache.

## 1.1.6

### Fixed
- **PostgreSQL sites no longer crash PHP-FPM on macOS.** The first PostgreSQL connection in each FPM worker crashed it with SIGSEGV, so the site returned a 503. libpq's default `gssencmode=prefer` looks for a Kerberos ticket, and Kerberos reads CFPreferences, which isn't safe in a process that has forked without exec, as FPM workers have. PHP-FPM pools on macOS now set `PGGSSENCMODE=disable`. Local sites never use GSSAPI encryption, and connections skip the Kerberos lookup. Run `reeve php restart <version>` for each PHP version your PostgreSQL sites use.

## 1.1.5

### Fixed
- **PHP can call your local HTTPS sites.** `reeve ssl trust` put reeve's certificate authority in the system trust store, which browsers and the system `curl` read, but Homebrew's PHP links Homebrew's OpenSSL and reads its own CA bundle instead. So `file_get_contents('https://other-site.test/')`, Guzzle or cURL calls from one local site to another failed certificate verification. `ssl trust` now also gives each PHP version a CA bundle (PHP's default CAs plus reeve's) through a `zz-reeve-ca.ini` file in its `conf.d`, and restarts any running PHP-FPM. Command-line PHP picks it up too, and `ssl untrust` removes it. Starting an FPM refreshes the bundle when Homebrew updates its CAs. `reeve doctor` shows whether each PHP version trusts local HTTPS. Run `reeve ssl trust` once to set it up.
- **`reeve init` on Linux can enable lingering for you.** When `loginctl enable-linger` is denied, which it is outside a desktop login, init now offers to run it with sudo instead of just printing the command. It then waits a moment for the systemd user instance to start before checking it, so a successful run no longer warns that `systemctl --user` isn't responding.
- **Clearer help when there's no systemd user session.** The warning now explains that reeve needs your user's systemd instance, that `su` and `docker exec` shells don't start one, and that on WSL systemd has to be turned on with `[boot] systemd=true` in `/etc/wsl.conf` followed by `wsl --shutdown`.
- **`systemctl --user` works when `XDG_RUNTIME_DIR` isn't set.** reeve now falls back to `/run/user/<uid>` when the user bus exists there, so it can manage its services from shells that don't set the variable, such as `sudo -u` or `machinectl` sessions.

## 1.1.4

### Fixed
- **`vhost add --proxy` no longer needs `--root`.** The README's `reeve vhost add ui.test --proxy http://localhost:5173 --server caddy --ssl` failed with `the following required arguments were not provided: --root`. `--root` is now optional when `--proxy` is given, the same as `--php`, and still required for every other vhost.
- **Caddy proxy vhosts apply without PHP.** `reeve apply` refused a Caddy `--proxy` vhost with "vhost 'x' needs PHP — run `reeve php install `" because a check ahead of rendering asked every vhost for a PHP version, proxies included. Only PHP vhosts are checked now, on Caddy, Apache and nginx alike.
- **Apache proxy vhosts work.** reeve never loaded `mod_proxy_http`, so every request to an Apache `--proxy` vhost was a 500 (`AH01144: No protocol handler was valid for the URL`). It's now part of the base module set, and `ProxyPass` carries `upgrade=websocket` so WebSockets pass through too. Run `reeve apply`.
- **nginx proxy vhosts keep the port in `Host`.** They sent `Host $host`, which drops the port, so on reeve's nginx (2443) an app saw `Host: app.test` while the browser's `Origin` was `https://app.test:2443`. Apps and frameworks that check Origin for CSRF refused every POST with a 403. They now send `Host $http_host`. Run `reeve apply`.
- **Server-sent events, WebSockets and dev-server hot reload work through nginx proxy vhosts.** With proxy buffering on, small writes such as SSE events sat in nginx's TLS buffer and the stream never opened, and with no `Upgrade`/`Connection` headers WebSockets failed, so Vite and webpack hot reload never connected. Proxy vhosts now use HTTP/1.1 to the upstream, pass WebSocket upgrades, turn buffering off and allow an hour of idle time. nginx's HTTPS listeners also enable HTTP/2. Run `reeve apply`. Vite 6 and later also need the dev TLD in `server.allowedHosts`, which the README now covers.
- **Piping reeve into `head` no longer panics.** `reeve vhost list | head -1` printed a `failed printing to stdout: Broken pipe` panic once `head` stopped reading. reeve now exits quietly with status 141, the same as any tool stopped by SIGPIPE.

## 1.1.3

### Fixed
- **WordPress `debug.log` fills again.** PHP-FPM pools set `error_log` as a normal PHP value instead of an admin value, so apps such as WordPress (`WP_DEBUG_LOG`) can send their errors to their own log file. Reeve's PHP log stays the default. Thanks to MatejPodstrelenec (#7). Run `reeve apply` to rewrite the pools.
- **Grav sites on nginx and Caddy follow Grav 2.2.19's server rules.** Avatar images under `user/accounts` load again, page routes that merely contain a folder name such as `/cache/` or `/tmp/` reach Grav, and the rules now also keep `tmp/`, `webserver-configs/`, hidden files (except `/.well-known/`), Markdown source files such as `CHANGELOG.md`, JSON files under `system/`, `vendor/` and `user/`, and scripts in `images/` and `assets/` private. Run `reeve apply` to rewrite existing vhosts.
- **Grav multisites served by nginx or Caddy load their themes and plugins.** The Grav security rules refused everything under `user/env/`, which is where a multisite keeps each site's themes, plugins and media, so their CSS, JavaScript and images returned 403. They now block only the `config`, `accounts` and `data` folders inside each `user/env/<name>/`, the same as Grav 2.2.4's own server configs (getgrav/grav#4335). Run `reeve apply` to rewrite existing vhosts.

## 1.1.2

### Added
- **`reeve php restart <version>`.** Restarts a version's FPM master and re-applies its settings. Until now the only way to do that from the CLI was re-running `php set` with the value it already had.

### Fixed
- **`reeve apply` no longer leaves a web server stopped.** A restart is a launchd bootout followed by a bootstrap, and reeve retried the bootstrap for only about a second while the old process finished exiting. When an Apache child was still busy with a request at shutdown (the error log shows `AH00045: child process … still did not exit`), shutdown took longer than that. The bootstrap then failed with launchd's `Bootstrap failed: 5: Input/output error … Try re-running the command as root`, and apply bailed with Apache booted out: every site refused connections until `reeve server start apache`. It looked tied to deleting a parked site folder only because that was what prompted the apply. A restart now waits for launchd to finish removing the old job (up to 30 seconds, past launchd's own 20-second kill timeout) before starting the new one.
- **One server failing no longer stops `reeve apply` in its tracks.** A server whose config won't validate or whose restart fails is now reported with its current state and the command that brings it back. The remaining servers and every PHP master are still applied, and the command exits non-zero at the end. The dashboard's `a` does the same.
- **Command-line PHP no longer runs with Xdebug in debug mode.** Homebrew's `ext-xdebug.ini` sets `xdebug.mode=debug`, and reeve's on/off only ever applied to FPM, so any version with Xdebug installed ran every CLI script with the debugger instrumenting it (about 7× slower on function calls: composer, test suites, `bin/grav`, benchmarks). reeve now writes its own `conf.d/zz-reeve-xdebug.ini` alongside it with `xdebug.mode = "off"`, which sorts later and so overrides it. The file is kept in sync whenever that version's FPM master starts and removed once Xdebug isn't installed. Homebrew's own file is left untouched. Web requests still follow `reeve xdebug`, and a single CLI run can still be debugged with `XDEBUG_MODE=debug XDEBUG_SESSION=1 php script.php`.
- **phpinfo shows Xdebug as `off` rather than "no value".** PHP's ini parser turns a bare `off` into an empty string. Xdebug treated that as off, but it read like a broken setting. The FPM startup define is now quoted.
- **`opcache.memory_consumption` actually resizes OPcache.** It was written into the FPM pool as a `php_admin_value`, but OPcache sizes its shared memory in the FPM master before any pool config is read. So `reeve php set 8.3 opcache.memory_consumption 512` restarted FPM and reported success while OPcache stayed at 128 MB. `opcache_get_configuration()` still reported 512, and `opcache_get_status()` showed the gap as hundreds of MB of phantom "used" memory. It's now passed to the master as a startup define, like `opcache.enable` already was, and only once you've set it, so a version you haven't touched keeps whatever its ini files say.

## 1.1.1

### Added
- **`reeve xdebug on` / `off` / `toggle`.** Xdebug can now be switched from anywhere without naming a PHP version: run it inside a project and it acts on that site's PHP version, otherwise on the default one. Name a version (`reeve xdebug on 8.4`) or a site (`reeve xdebug off grav.test`) to pick another, or pass `--all`. `on` leaves an already-enabled mode alone, so a running profile stays a profile. `reeve xdebug` on its own lists every version's mode, start policy, client host and port, IDE key and output dir, and marks which one the current folder maps to. When a folder is served by several vhosts on different PHP versions, reeve asks you to name one rather than guessing. Turning Xdebug on for one site reminds you it applies to every site on that version, since Xdebug lives in the FPM master. `reeve php xdebug <ver>` accepts `on` and `toggle` too.
- **Xdebug options in the dashboard and on the CLI.** Press **`o`** on the PHP panel for a per-version Xdebug form: mode, `start_with_request` (`auto` follows the mode: `trigger` for debug, `yes` for profile), client host, client port, IDE key and profiler output dir. `X` still cycles the mode in one keypress. The same options are available as `reeve php set <ver> xdebug.<option> <value>` and are shown by `reeve php settings`. Everything is validated before anything is saved, a missing output dir is created (Xdebug otherwise fails silently when it can't write a profile), and options are passed as FPM startup defines like the mode already was, so Homebrew's `ext-xdebug.ini` can't override them. The client port was previously only changeable by editing `state.toml`.

## 1.1.0

### Added
- **Apache modules are now managed from reeve.** Homebrew's httpd ships around 110 modules and reeve loaded a fixed 14 of them, with no way to change that short of editing a generated file reeve overwrites on every apply. Now every server instance carries its own list: `reeve server mod list <name>` shows what's loaded and where it came from (`--all` for the whole catalog), `reeve server mod add <name> <module>` enables one, and `reeve server mod remove` turns it off again. In the dashboard, **`m`** on the Servers panel opens a filterable picker — type to narrow, space to toggle, enter to save. Module names are accepted in any spelling you'd naturally type (`deflate`, `mod_deflate`, `mod_deflate.so`, `deflate_module`), and a typo gets a "did you mean" rather than a dead end. Your picks live in `state.toml` and survive every re-render.
- **Prerequisites are resolved for you.** Apache doesn't chase module dependencies itself — you find out with a failed config test or an "Invalid command" 500 at request time. Enabling `mod_deflate` also loads `mod_filter` (without which `AddOutputFilterByType` isn't a valid directive), `lbmethod_byrequests` pulls in `mod_proxy_balancer`, `mod_proxy` and `mod_slotmem_shm`, `mod_dav_fs` pulls in `mod_dav`, and so on down a transitive table. Removal is guarded the same way: turning off something another enabled module needs is refused with the name of what needs it, instead of producing a config that won't start.
- **`mod_status` and `mod_info` arrive configured.** Both are inert without a handler location, so enabling them also renders one — `/server-status` and `/server-info`, restricted to local requests.
- **A bad module choice can't strand a server.** Every change is validated with `httpd -t` before it sticks; if the config doesn't pass, the selection is rolled back and the old config re-rendered, so you get an error message rather than a server that won't come up.

### Fixed
- **A `.htaccess` using `Redirect` no longer 500s.** `mod_alias` wasn't in the base module set, so a bare `Redirect 301 /old /new` — ordinary in WordPress, Grav and plenty of legacy sites — failed with `Invalid command 'Redirect'` on every request. Since reeve renders `AllowOverride All` on every vhost, it was inviting .htaccess files it couldn't actually serve. `mod_alias` is now always loaded, as it is in Homebrew's own stock httpd.conf.
- **`Options Indexes` actually produces a directory listing.** Every vhost has always rendered it, but `mod_autoindex` wasn't loaded, so a directory with no index file returned 404 instead of a listing. It's now part of the base set.
- **Only one MPM, always.** `mpm_prefork` and `mpm_worker` are kept out of the pickable catalog entirely: loading a second MPM alongside reeve's `mpm_event` is a hard startup failure (`AH00534: More than one MPM loaded`), not something you'd want to discover after an apply.

## 1.0.2

### Added
- **Managed services' listening ports are configurable and remembered.** Mailpit's SMTP port is the one that bites — plenty of machines already run another mail catcher on `:1025` — but every service is covered: mailpit takes `smtp` and `ui`, the databases, Redis and memcached take `port`. Set one with `reeve service set mailpit smtp 1026`, or press **`s`** on the Services panel in the dashboard; `reeve service ports <kind>` lists the keys, current values and defaults. The port is stored in `state.toml`, passed to the service on every start, and used for reeve's own health probe and port-handoff check, so it survives restarts and reboots. A running service is restarted on the spot; a stopped one picks the new port up when it starts. Ports already claimed by another reeve service, a web server or an unrelated process are rejected before anything is saved, and a service left alone keeps tracking the Homebrew formula's own default.

## 1.0.1

### Fixed
- **A PHP version no longer vanishes when Homebrew's `php` formula moves to the next series.** Homebrew ships one unversioned `php` that tracks the newest series — it was 8.4, is 8.5, will be 8.6 — and publishes `php@<series>` only for the series that are *not* current. While a series is current, `php@<series>` is a bare alias with no `opt/php@<series>` link on disk. reeve decided "is this installed?" purely by that path existing, so the moment `brew upgrade` moved the unversioned keg onto a managed version, that version's FPM master, php-fpm binary path and CLI shims all silently pointed at nothing. Every PHP lookup now resolves the providing keg — a real `php@<version>` when one exists, otherwise the unversioned keg, verified by its actual version rather than its path name — so the current series runs correctly instead of reading as uninstalled.
- **`reeve php install <version>` no longer reports success without installing anything.** For the current series, `brew install php@8.5` resolves the alias, confirms the unversioned `php` keg and exits 0 while no `opt/php@8.5` ever appears — so reeve claimed success and `doctor` kept failing, with no command that could fix it. Installs now check whether the name resolves to a real formula before using it, and verify the keg afterwards rather than trusting brew's exit code.
- **`reeve apply` no longer aborts on the first PHP version it can't start.** One version whose keg Homebrew moved stopped every other version, server and vhost from being reconciled. Failures are now reported per version and the run continues.
- **`reeve doctor` says what actually happened.** A version taken by a series bump used to read `php@8.5 missing — run reeve php install 8.5`, which was both wrong and a dead end. It now names the unversioned keg's current series, reports the CLI shim separately when it's left dangling (which breaks `php` in every shell, not just reeve's), and warns when an FPM master is still up on a path whose PHP has changed underneath it.

### Added
- **`reeve php pin <version>` repairs a version whose Homebrew keg went away** — reinstalling `php@<version>` when that formula exists, or adopting the unversioned keg holding the series when it doesn't, then restarting FPM and re-linking a stranded CLI shim. The dashboard offers the same repair on **`H`** when it detects one.
- **The dashboard and `doctor` report which keg each version runs on.** A version riding the unversioned `php` keg is marked with `~` and a note naming the exact version it resolved to, since that keg moves on Homebrew's schedule rather than yours. `doctor` also reports the unversioned keg's current series on its own line.

## 1.0.0

First stable release. reeve has been in daily use driving a real multi-site, multi-PHP workspace since 0.1, and the CLI, `state.toml` and `config.toml` formats are now considered stable — they'll follow semver from here.

### Fixed
- **A default root typed with `~` now serves the directory you meant.** A server's default-site root was written into the generated config verbatim, but no backend expands a tilde itself — so `~/workspace/my-site` was resolved relative to the server's working directory and every request came back 404 while the dashboard cheerfully listed the correct path. Docroots are expanded to an absolute path before they reach Caddy, Apache or nginx, and are stored expanded when set from the TUI or `reeve server add --root`.

## 0.3.10

### Added
- **The TUI shows reeve's version** in the top-right of the header.

### Fixed
- **The dashboard now says when parked folders haven't been applied.** Parked sites are read from disk, so a folder created since the last `apply` appeared in the Parked list while no server was configured to serve it — and on a server with a catch-all default site it answered with the sites root instead of failing, so it looked like it was working. The panel title now reads `[2 not applied — press 'a']` until the config catches up.

## 0.3.9

### Fixed
- **Park changes now take effect when you make them.** Adding, editing or removing a park only wrote state — the servers kept serving the old settings until the next `apply`. Since the dashboard reads the new settings straight from state, a park re-pointed at PHP 8.5 showed 8.5 everywhere while the sites were still being served with 8.3. Both the TUI and `reeve park add` / `park remove` now apply straight after the change.
- **The park manager shows the park you're looking at.** Its form was always seeded from `sites_root` and the default PHP, so "manage parks" listed `~/webapps → *.test (caddy, 8.5)` while the form under it offered `~/Sites` and 8.3 — and submitting parked a second directory instead of editing the first. It now loads the selected park's settings (following the list as you move through it), labels itself "Edit this park", and keeps that park's TLD instead of silently rewriting it to the first configured one.

## 0.3.8

### Fixed
- **Linux browsers now actually trust the local CA.** On Linux the system trust store and the browser trust store are different things: `mkcert -install` added the CA to the system anchors — so `curl` verified and `doctor` passed — but Chromium and Firefox read an NSS database that mkcert only touches if it already exists, which on a fresh machine it doesn't. `ssl trust` now creates that database first, `doctor` reports the browser store separately when it's missing the CA, and both remind you that a running browser has to be fully quit before it picks the CA up.
- **A stopped server no longer looks like everything is fine.** `apply` printed a tick and `[stopped]`, `doctor` passed it as healthy, and the TUI's `a` skipped it entirely and said "applied 0 server(s)" — so a correctly configured site just refused connections with nothing anywhere saying why. All three now name the server and the command that starts it, and `apply` renders a stopped server's config so it's current when it does start.

## 0.3.7

### Fixed
- **TUI columns no longer drift on long hostnames.** The Vhosts and Parked panels padded the address to a fixed 30 columns, so anything longer pushed that row's `server`, `php` and `path` right and left the lists looking ragged. The address column is now sized to the widest address across both panels — capped so one outlier can't squeeze the path, and shortened with an ellipsis when it has to be (the link still opens the full address).

## 0.3.6

### Added
- **`reeve vhost show <host>`.** Prints how a host is actually served — which server and whether it came from a declared vhost or a parked folder, the project root, the resolved docroot, preset, PHP version, and the `.reeve.toml` feeding it (with the env names it contributes, or where reeve expected to find the file).

### Fixed
- **A misplaced `.reeve.toml` is no longer silent.** The file is read from the *project root*, so one dropped in the served docroot (`public/`, `web/`, `dist/`) or in a parked directory did nothing at all — the site kept serving, just without its env. `apply` now warns and names the path it should move to. (Re-opens/closes #4, thanks @frumbert.)

## 0.3.5

### Added
- **Per-project `.reeve.toml`.** Drop one in a project root to set its `docroot` (any subdir, e.g. `dist`), force a `preset` when auto-detection guesses wrong, and declare `[env]` variables that reach PHP via `getenv()` / `$_SERVER` on every request. It works for parked and declared sites alike, is rendered natively on each backend (Apache `SetEnv`, nginx `fastcgi_param`, Caddy `php_fastcgi { env … }`), and is re-read on every `apply`. Malformed files, parent-escaping docroots, and invalid variable names fail `apply` with an error naming the file; nginx additionally refuses values containing `$`, which it would interpolate and cannot escape. (Closes #4, thanks @frumbert.)
- **`public` preset.** A generic app served from its `public/` subdir with no framework-specific rewrites — selectable with `--preset public` and in the TUI.

### Fixed
- **Parked projects with a static `public/` were served from the wrong directory.** A folder whose only index was `public/index.html` (a Vite/Astro/Eleventy build, say) was picked up as a site but served from the project root, so you got a directory listing instead of the page. It now gets the `public` preset; a bare `public/index.php` does too, instead of being labelled `laravel`. (Closes #5, thanks @frumbert.)
- **`SetEnv` in `.htaccess` no longer 500s on Apache.** reeve's httpd didn't load `mod_env`, so `SetEnv`/`PassEnv`/`UnsetEnv` were "Invalid command" errors. It's now part of the base module set.
- **Apache now passes the `Authorization` header to PHP-FPM** (`CGIPassAuth On`), matching nginx and Caddy, so bearer-token and Basic-auth APIs work without the `SetEnvIf Authorization` `.htaccess` workaround.

## 0.3.4

### Fixed
- **Xdebug `debug` mode no longer fights itself across vhosts.** The FPM master
  started every request with `xdebug.start_with_request=yes`, so any request
  from any vhost — a background AJAX call, another site you had open — raced for
  the IDE's debug connection. IDEs accept one simultaneous connection by
  default, so the page you actually wanted to debug would silently never attach.
  `debug` now uses `trigger`: sessions start on demand, from an IDE debug run
  configuration, a browser extension, or `?XDEBUG_SESSION=1` on the URL.
  `profile` mode is unchanged and still profiles every request.
  (Thanks @ruslanbelziuk.)

## 0.3.3

### Added
- **Live traffic monitor.** Press `t` in the dashboard (or run `reeve traffic`)
  for a full-screen live view of requests hitting your sites: a requests/sec
  chart over the last couple of minutes, status-class breakdown (2xx/3xx/4xx/5xx)
  with latency and bytes, top hosts and top paths, and a color-coded live
  request tail. `←`/`→` cycles the scope through all servers, each server, and
  each vhost (declared + parked); `PgUp`/`PgDn` jumps through long filter lists;
  `/` starts a live text search that narrows everything by host, path, or
  server name (enter keeps it, esc clears it).
  The collector tails the access logs on background threads only while the
  dashboard runs, keeps the last 10 minutes of events, and survives
  closing/reopening the view.
- **Consistent access logs on every backend.** Each server now writes an access
  log to the same standard path, `logs/server-<name>-access.log`. Apache and
  nginx share one flat, greppable format (timestamp, vhost, method, URI, status,
  bytes, duration, client); Caddy — which can't be shaped into a custom line
  format — writes its native JSON to the same path, and reeve parses both into
  the same event stream. No more hunting for where each web server keeps its
  logs.
- **Access and error logs are now first-class log targets.** `reeve logs` lists
  `server-<name>-access` for every server (and `server-<name>-error` for
  Apache/nginx, which split errors into their own file), so
  `reeve logs server-caddy-access --follow` works like any other target.

## 0.3.2

### Fixed
- **DNS setup no longer fails silently without a GUI session.** `reeve dns setup`
  (and the TUI's `D`) escalates to write the root-owned system resolver. On
  macOS it used only the native admin dialog (osascript `with administrator
  privileges`), which can't be drawn over SSH or from a headless context — so it
  failed with "admin authorization was cancelled or failed" without ever
  prompting. reeve now detects whether a GUI session can host that dialog (a real
  user at `/dev/console`, not a remote shell) and, when it can't, falls back to
  an interactive terminal `sudo`. In the TUI the dashboard suspends around the
  prompt so the password entry is visible, then resumes — the same treatment the
  other privileged operations already use. Linux always takes the interactive
  path, which also fixes the prompt being swallowed by the TUI's alternate
  screen. Neither path lets a password flow through reeve's own process.

## 0.3.1

### Fixed
- **`--ssl` vhosts now redirect plain HTTP to HTTPS** on all three backends
  (Apache, Caddy, nginx). Previously an SSL vhost was rendered only on the HTTPS
  port, so visiting the bare `http://` URL either returned a confusing 403
  (Apache with no default site) or silently served the catch-all default site's
  content instead of the real one. Each SSL vhost now also gets a companion
  HTTP block that issues a 301 to the HTTPS URL, preserving the request path and
  query, and including the HTTPS port when it is non-standard (e.g. caddy 1443,
  nginx 2443). On Apache the redirect vhosts render after the default-site
  catch-all so that catch-all remains the default for genuinely unmatched hosts.

## 0.3.0

### Added
- **Linux support.** reeve now runs on Linux (Ubuntu-first) against Homebrew on
  Linux (Linuxbrew), with the same workflow as macOS: `init`, `php install`,
  `server add`, `vhost add`, `apply`, `dns setup`, `ssl trust`, the TUI, and
  `doctor` all work end-to-end. Managed services run as systemd **user** units
  (`~/.config/systemd/user/reeve-*.service`) instead of launchd agents, selected
  at compile time so macOS behavior is unchanged. `init` enables login lingering
  (so services persist across logout and start at boot) and offers to allow
  unprivileged binding to :80/:443 via a `sysctl` drop-in. DNS integrates with
  systemd-resolved (a `resolved.conf.d` drop-in in place of `/etc/resolver`);
  SSL trust verifies against the system CA store with `openssl verify`; and the
  FPM pool runs under the user's real primary group rather than macOS's `staff`.
  `doctor` gains Linux checks for the systemd user bus, login lingering, and the
  privileged-port sysctl.

### Fixed
- `doctor` now judges a web server on the ports it actually binds (HTTP, HTTPS,
  or both) instead of assuming HTTP. An HTTPS-only server (all-SSL vhosts, no
  default site) is now reported as running on :443 rather than failing with
  "not listening on :80". On Linux the listener probe uses `ss` (iproute2),
  which is present on minimal installs where `lsof` is not.

## 0.2.8

### Added
- Set the CLI `php` version straight from the dashboard: press `C` on the PHP
  panel to point the `~/.reeve/bin` shim at the selected version (the same thing
  `reeve php cli <ver>` does), without dropping to a terminal. The PHP panel
  title now shows the current CLI version, e.g. `PHP  (cli: 8.5)`.

### Changed
- Changing the default PHP version now takes effect immediately. Setting the
  default (via `reeve php use <ver>`, or `d` on the dashboard's PHP panel) also
  re-renders and restarts every *running* server that serves a catch-all default
  site (e.g. `localhost` serving the sites root). Previously the default site's
  FPM socket is baked into each server's config, so the change didn't reach a
  running server until it was manually restarted — the default site kept serving
  the old version. Only running default-site servers are touched; stopped ones
  are left stopped.

## 0.2.7

### Added
- Vhost and Parked URLs in the dashboard are now real OSC 8 hyperlinks. Capable
  terminals (iTerm2, Ghostty, WezTerm, Kitty, …) make them click-to-open
  (usually with the terminal's modifier, e.g. Cmd-click in iTerm2), instead of
  relying on loose URL auto-detection. Terminals without OSC 8 support just
  render the plain underlined text, unchanged. Because ratatui's cell buffer
  can't carry OSC 8, the links are stamped onto the terminal after each draw and
  re-applied on scroll/selection changes.

### Changed
- The URL underline now spans only the address itself, not the padding out to
  the column width, so it lines up with the terminal's own hyperlink underline.

## 0.2.6

### Fixed
- FPM masters failing to start on macOS 26 (Tahoe) with "FPM master started
  but its socket never appeared". reeve now loads launchd jobs with the modern
  `launchctl bootstrap`/`bootout` API (in the `gui/<uid>` domain) instead of the
  legacy `load -w`/`unload`. On recent macOS, `load -w` silently refuses to
  start a label that launchd has marked *disabled* (e.g. after an earlier
  crash-loop auto-disabled it) while still reporting success; loading now runs
  `launchctl enable` first to clear that sticky state, and retries `bootstrap`
  while a just-removed job is still tearing down.
- `php install` no longer reports an FPM master as "ready" when it isn't. The
  post-start health check now requires launchd to actually own a running master
  (a real PID) *and* the socket to be live — previously a leftover or hand-run
  socket at the same path could make a failed start look successful. The old
  socket is also removed before restart so a stale one can't mask a failure.

## 0.2.5

### Added
- Per-server default-site docroot. Each server can have its own `default_root`
  (CLI `server add --root <dir>`, or the "Default root" field in the server
  edit modal); unset falls back to the global `sites_root`, so existing setups
  are unchanged. The Servers panel now shows each server's effective default
  root, aligned with the vhost/parked path column.

### Changed
- TUI path columns abbreviate your home directory to `~` (paths outside home
  stay absolute) — shorter and easier to scan.

## 0.2.4

### Added
- `php cli` and `reeve init` now offer to add `~/.reeve/bin` to your shell
  profile (`~/.zshrc` / `~/.bash_profile`) so a CLI PHP switch actually takes
  effect, instead of only printing the line. It skips the prompt when the line
  is already there (just tells you to reload the shell), prints `fish_add_path`
  guidance for fish, and never blocks when stdin isn't a TTY.

## 0.2.3

### Added
- `php cli [version]` — switch the terminal `php` (and `pecl`/`phpize`/
  `php-config`/`phar`) to an installed version, like the old `sphp`. It works
  by repointing symlinks in `~/.reeve/bin`, so Homebrew's link state is never
  touched and switching is instant. Add `~/.reeve/bin` to the front of your
  PATH once; `doctor` warns if it isn't, and `php cli` with no version reports
  the current one.

### Fixed
- When an FPM master's socket never appears, `php install` / `apply` now run
  `php-fpm -t` in-process and tail the FPM error log to report the real cause.
  Previously the error pointed at the launchd log, which is usually empty —
  php-fpm writes startup errors to its own `error_log`, and a dyld/link failure
  dies before any log opens — so the failure was undiagnosable.

## 0.2.2

### Added
- `update [--check]` — self-update reeve to the latest GitHub release. Detects
  how reeve was installed: Homebrew and cargo installs print the right upgrade
  command, while a plain binary (e.g. under `~/.local/bin`) is downloaded and
  replaced in place. `--check` only reports whether a newer version exists.

## 0.2.1

### Fixed
- Vhost save no longer appends the hostname to a docroot that ends in a slash.
  The path dropdown leaves a trailing slash when you enter a folder, so editing
  a vhost to point at a shared directory (e.g. `~/workspace/`) silently became
  `~/workspace/<host>`, a missing folder Apache served as 403 Forbidden. The
  host is now only appended for a brand-new vhost left at the untouched default
  sites root; otherwise the chosen directory is used verbatim, letting several
  hosts share one docroot.

## 0.2.0

Stack expansion (databases/services, PHP tuning, presets, parking),
full TUI/CLI parity, and performance/correctness fixes.

### Added
- `logs <target> [-n N] [--follow]` — view or tail any managed service's log
  (server, PHP-FPM, dnsmasq, service); omit the target to list what's available.
  The TUI gains an `L` log viewer for the focused row.
- `doctor` — one-shot stack diagnosis (Homebrew, web servers, FPM sockets, DNS
  resolvers, mkcert CA, port conflicts, services) as pass/warn/fail lines; the
  TUI title bar shows a live health dot.
- **Per-version PHP runtime settings**: `php settings <ver>` shows the effective
  php.ini / OPcache / FPM-pool values, `php set <ver> <key> <value>` overrides
  one (the FPM pool, previously hardcoded, is now fully data-driven). The TUI
  PHP panel gains an `s` settings modal.
- **Xdebug toggle**: `php xdebug <ver> off|debug|profile` (installs Xdebug via
  pecl on first enable, manages `xdebug.mode`/client port). The TUI cycles it
  with `x` and marks active versions in the PHP panel.
- **Managed services tier**: `service add|start|stop|restart|remove|list` for
  MySQL, MariaDB, PostgreSQL, Redis, memcached, and Mailpit — installed via
  Homebrew and supervised by launchd, adopting each formula's default datadir
  (no initdb). New **Services** panel in the TUI with an add-picker. `doctor`
  and `logs` cover services too.
- Web-server backends now install their Homebrew formula up front on
  `server add` / first start (visible brew output) instead of stalling silently.
- **Framework presets**: `vhost add --preset laravel|wordpress|symfony|grav|drupal`
  sets the conventional public docroot (Laravel/Symfony `public/`, Drupal `web/`)
  and per-backend rewrites. Selectable in the TUI new-vhost wizard. A server's
  catch-all **default site** can take a preset too (`server add --preset …`, or
  the TUI new-server wizard), so the non-vhost webroot gets front-controller
  routing instead of plain file serving.
- **Grav security rules for nginx & Caddy**: the `grav` preset now emits the
  access-control rules Grav's `.htaccess` provides on Apache — blocking direct
  access to `user/{accounts,config,env}`, non-media files under `user/data`,
  scripts in `system`/`vendor`/`user`, dotenv files, etc. (mirrors Grav 2.0's
  shipped `webserver-configs`). Caddy uses `path_regexp` matchers since its
  inline path matchers don't support regex.
- **Reverse-proxy vhosts**: `vhost add --proxy http://localhost:5173` renders a
  proxy vhost (no PHP) on Caddy/nginx/Apache — for Vite, Node, and other
  upstream dev servers.
- **Directory parking** (Valet-style): `park add <dir> --server <s> --php <v>`
  auto-serves every web subfolder as `<folder>.<tld>` with framework
  auto-detection (Laravel/Symfony/Drupal/WordPress/Grav); new folders appear on
  the next `apply`. `park list|remove`, and parked sites show (read-only) in a
  dedicated, scrollable **Parked** TUI panel separate from declared vhosts.
- **Mouse + scrolling in the TUI**: click a panel/row to focus and select it,
  the scroll wheel scrolls the panel under the cursor, and `PageUp`/`PageDown`/
  `Home`/`End` page through long lists. Panels taller than their box (e.g. a
  parked `~/Sites` with dozens of projects) now scroll to keep the selection in
  view instead of clipping.
- **Full TUI/CLI parity**: the new-vhost wizard gained a reverse-proxy field, a
  park manager (`p`) handles add/remove, `?` opens the full `doctor` report, and
  `T` runs `ssl trust` — so everything the CLI can do is reachable in the TUI.
- **Secret path anonymizer** (`~` in the TUI, intentionally absent from the key
  bar): rewrites your real home directory to `/Users/andy` in every displayed
  path — Vhosts/Parked docroots, the status line, the log viewer, and the
  `doctor` report — so screenshots don't leak your username. Editable fields are
  left untouched.
- **Honest, port-aware server status**: `server list`, `doctor`, and the TUI
  server panel now report what launchd *and* the network agree on — `running`
  only when the port is actually bound, otherwise `loaded, not bound`,
  `:<port> held by <process>`, or `crashed`. `server start`/`restart` run a
  preflight that refuses to launch when a process reeve doesn't manage already
  holds a target port, naming the holder instead of silently failing to bind.

### Changed
- **Consistent TUI shortcuts**: `r` = restart, `x` = stop, and `R`/`Del` =
  remove in *every* panel (previously `r` removed in the PHP/Vhosts panels and
  `x` toggled Xdebug). Xdebug moved to `X`. Editing/adding/removing a vhost now
  auto-applies (re-renders + restarts the running servers) instead of asking you
  to restart the server by hand.
- **Sortable Vhosts panel**: keys `1`-`4` sort by host/server/php/path, pressing
  the same column again flips direction. Installed PHP versions list ascending
  (7.3, 8.3, 8.4, …) rather than in install order.

### Fixed
- **Auto-hand off from `brew services`**: when a server or service starts and a
  conflicting `brew services` instance of the same software (e.g. a leftover
  `brew services start redis`/`httpd`) is holding the port, reeve now stops that
  job and reports the handoff, instead of crash-looping on the held port. A
  hand-launched (non-brew) process still yields the clear "port held by …" error.
- **Parked folders with awkward names** are slugified into valid hostnames — a
  folder literally named `grav-helios 2` becomes `grav-helios-2.test` instead of
  producing an invalid host that mkcert rejects and aborts the whole `apply`.
- `apply` now reconciles **every** PHP-FPM master (not just whichever was last
  touched), so launchd/plist changes propagate to all installed versions.
- **launchd jobs run at interactive QoS, not `Background`.** Every reeve service
  plist set `ProcessType=Background`, which on Apple Silicon throttles the job
  onto efficiency cores at low priority — making each PHP-FPM request 3–5× slower
  than the same PHP under brew's (un-throttled) httpd. A Grav admin dashboard
  load went from ~5.5s to ~0.5s after switching to `ProcessType=Interactive`.
- **Apache HTTP keep-alive** is now enabled (`KeepAlive On` + tunable
  `KeepAliveTimeout` / `MaxKeepAliveRequests`). reeve builds Apache's config
  from scratch, where keep-alive was effectively off, so a browser opened a
  fresh TCP+TLS connection per asset — markedly slower for asset-heavy pages.
- **Xdebug and `opcache.enable` are forced as php-fpm startup defines** (`-d`)
  instead of pool `php_admin_value`s. A pool value does not reliably override a
  `zend_extension`'s startup mode, so Homebrew's `ext-xdebug.ini`
  (`xdebug.mode=debug`) left Xdebug instrumenting every call — a 5–50× slowdown
  for Twig/Grav and other function-heavy code, and it disabled OPcache JIT.
  Setting `opcache.enable` per-request also made PHP warn on every request.

## 0.1.0

Initial release.

### Added
- `init` — detect Homebrew (offer to install if missing), scaffold config/state,
  report any existing `php@*` installs for adoption.
- Declarative model: `state.toml` (servers, PHP versions, vhosts) as the single
  source of truth; native configs are rendered into `generated/` and launchd
  services reconciled to match.
- **Per-vhost PHP** via PHP-FPM, one launchd-managed master per version on its
  own socket. `php install` (installs or adopts a brew `php@x.y`), `php list`,
  `php use`.
- **PHP extension management** per version: `php ext add|remove|list` via that
  version's `pecl`, with FPM auto-restart and dangling-ini cleanup on removal.
- **Web server backends** behind one trait: **Caddy**, **Apache** (event MPM +
  mod_proxy_fcgi), **nginx** (fastcgi_pass). `server add|start|stop|restart|list|remove`,
  each server independent and able to run alongside others on different ports.
- **Local SSL** via a shared mkcert CA: `ssl mint|trust|ca`, with auto-minting
  for `--ssl` vhosts during `apply`/`start`.
- **Wildcard DNS** for the dev TLD via a user-run dnsmasq on an unprivileged
  port: `dns setup|status`.
- **TUI dashboard** (run with no arguments): stacked Servers / PHP / Vhosts
  panels with live status and start/stop/restart/apply actions, sharing one
  lifecycle engine with the CLI.
- `apply` (render + reconcile) and `validate` (per-backend native config test).

### Known limitations
- **OpenLiteSpeed** is wired in but unusable on macOS: the only community
  Homebrew tap fails to build its deprecated `admin_php` dependency against the
  macOS 26 SDK. Use Caddy, Apache, or nginx.
- Setting up system-wide `*.test` resolution writes `/etc/resolver/<tld>`, which
  requires a one-time `sudo` (that path is root-owned). Everything else runs as
  your user with no sudo.
