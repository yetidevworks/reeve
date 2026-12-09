//! PHP extension management, per version, via that version's own `pecl`/`php`
//! binaries. Each PHP version's extensions are independent — installing `redis`
//! for 8.3 doesn't touch 8.4.
//!
//! Extensions that ship inside php-src (`intl`, `gmp`, `sodium`, …) aren't on
//! PECL for modern PHP, or only as long-dead PHP 5 packages, so those are built
//! from the matching php-src release instead; see [`build_bundled`].

use crate::brew::Brew;
use crate::php::{formula, keg, Keg};
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn php_bin(brew: &Brew, version: &str) -> PathBuf {
    brew.opt(&formula(version)).join("bin/php")
}

fn pecl_bin(brew: &Brew, version: &str) -> PathBuf {
    brew.opt(&formula(version)).join("bin/pecl")
}

/// Loaded modules for a version (`php -m`), excluding section headers.
pub fn list(brew: &Brew, version: &str) -> Result<Vec<String>> {
    let php = php_bin(brew, version);
    if !php.exists() {
        bail!("PHP {version} is not installed");
    }
    let out = Command::new(&php)
        .arg("-m")
        .output()
        .with_context(|| format!("Failed to run `php -m` for {version}"))?;
    if !out.status.success() {
        bail!("`php -m` failed for {version}");
    }
    let mods = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('['))
        .map(|l| l.to_string())
        .collect();
    Ok(mods)
}

/// Is an extension currently loaded for a version (case-insensitive `php -m`)?
pub fn is_loaded(brew: &Brew, version: &str, name: &str) -> Result<bool> {
    let mods = list(brew, version)?;
    Ok(mods.iter().any(|m| same_module(m, name)))
}

/// Does a `php -m` line name this extension? OPcache lists itself as
/// "Zend OPcache" while its file and ini name are `opcache`.
fn same_module(listed: &str, name: &str) -> bool {
    listed.eq_ignore_ascii_case(name)
        || (name.eq_ignore_ascii_case("opcache") && listed.eq_ignore_ascii_case("Zend OPcache"))
}

/// Install + enable an extension via PECL for a specific version.
/// Auto-accepts PECL's interactive prompts with default answers.
pub fn add(brew: &Brew, version: &str, name: &str) -> Result<()> {
    // The PHP formula built it already and only the ini line is missing.
    if let Some(so) = shipped_so(brew, version, name) {
        println!("Enabling the {name} that PHP {version}'s formula ships…");
        return enable(brew, version, name, &so);
    }
    if BUNDLED.contains(&name) && build_bundled(brew, version, name)? {
        return Ok(());
    }
    let pecl = pecl_bin(brew, version);
    if !pecl.exists() {
        bail!(
            "pecl not found for PHP {version} (is {} installed?)",
            formula(version)
        );
    }
    ensure_build_tools(brew)?;
    if let Some(dir) = ensure_pecl_link(brew, version)? {
        println!("Linked {} to Homebrew's shared pecl folder", dir.display());
    }

    println!("Building {name} for PHP {version} via pecl…");
    let mut child = build_command(brew, &pecl)
        .args(["install", "-f", name])
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to spawn pecl install {name}"))?;
    // Feed newlines so config prompts (e.g. apcu's debug question) take defaults.
    if let Some(stdin) = child.stdin.take() {
        let mut stdin = stdin;
        let _ = stdin.write_all(b"\n\n\n\n\n\n\n\n");
    }
    let status = child.wait().context("pecl install failed to run")?;
    if !status.success() {
        bail!("pecl could not build '{name}' for PHP {version}");
    }
    Ok(())
}

/// Uninstall an extension via PECL for a specific version. Tolerates the
/// extension not being installed.
pub fn remove(brew: &Brew, version: &str, name: &str) -> Result<()> {
    let pecl = pecl_bin(brew, version);
    if !pecl.exists() {
        bail!("pecl not found for PHP {version}");
    }
    let out = Command::new(&pecl)
        .args(["uninstall", name])
        .output()
        .with_context(|| format!("Failed to run pecl uninstall {name}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.contains("not installed") && !stderr.trim().is_empty() {
            bail!("pecl uninstall failed: {}", stderr.trim());
        }
    }
    // A bundled extension reeve built from php-src isn't pecl's to remove.
    if BUNDLED.contains(&name) {
        if let Ok(dir) = php_config(brew, version, "--extension-dir") {
            let so = Path::new(&dir).join(format!("{name}.so"));
            if so.exists() {
                fs::remove_file(&so)
                    .with_context(|| format!("Failed to remove {}", so.display()))?;
            }
        }
    }
    // pecl removes the .so but leaves its `extension=<name>.so` line behind,
    // which then errors on every startup. Strip any dangling entry ourselves.
    strip_extension_lines(brew, version, name)?;
    Ok(())
}

/// Extensions that live in php-src's `ext/` folder. PECL either doesn't carry
/// them for modern PHP or only has a PHP 5 era package that can't build against
/// PHP 8 (`intl`'s includes `php_smart_str.h`, which is long gone), so reeve
/// builds these from the php-src release matching the installed PHP. One that
/// has since left php-src (`imap` and `pspell` moved to PECL in 8.4) falls back
/// to pecl. Always-compiled ones (`date`, `pcre`, `spl`, `standard`, …) and
/// `opcache`, which Homebrew always builds, are left out.
const BUNDLED: &[&str] = &[
    "bcmath",
    "bz2",
    "calendar",
    "ctype",
    "curl",
    "dba",
    "dom",
    "enchant",
    "exif",
    "ffi",
    "fileinfo",
    "filter",
    "ftp",
    "gd",
    "gettext",
    "gmp",
    "iconv",
    "imap",
    "intl",
    "ldap",
    "mbstring",
    "mysqli",
    "odbc",
    "pcntl",
    "pdo_dblib",
    "pdo_firebird",
    "pdo_mysql",
    "pdo_odbc",
    "pdo_pgsql",
    "pdo_sqlite",
    "pgsql",
    "phar",
    "posix",
    "pspell",
    "readline",
    "shmop",
    "simplexml",
    "snmp",
    "soap",
    "sockets",
    "sodium",
    "sqlite3",
    "sysvmsg",
    "sysvsem",
    "sysvshm",
    "tidy",
    "tokenizer",
    "xml",
    "xmlreader",
    "xmlwriter",
    "xsl",
    "zip",
];

/// Homebrew formulae a bundled extension builds against, and the configure flag
/// that takes the first one's prefix when the extension doesn't find it through
/// pkg-config. Several of these are keg-only (`icu4c`, `libpq`, …), so they
/// are invisible to configure unless reeve points at them.
fn source_deps(name: &str) -> (&'static [&'static str], Option<&'static str>) {
    match name {
        "intl" => (&["icu4c"], None),
        "sodium" => (&["libsodium"], None),
        "zip" => (&["libzip"], None),
        "xsl" => (&["libxslt"], None),
        "gmp" => (&["gmp"], Some("--with-gmp")),
        "bz2" => (&["bzip2"], Some("--with-bz2")),
        "tidy" => (&["tidy-html5"], Some("--with-tidy")),
        "gettext" => (&["gettext"], Some("--with-gettext")),
        "ldap" => (&["openldap"], Some("--with-ldap")),
        "pgsql" => (&["libpq"], Some("--with-pgsql")),
        "pdo_pgsql" => (&["libpq"], Some("--with-pdo-pgsql")),
        _ => (&[], None),
    }
}

/// The folder a PHP keg's own shared modules live in, `<keg>/lib/php/<api>`.
/// Taps such as shivammathur/php build `intl` and `opcache` as shared modules
/// here and enable them in their post-install; PHP also falls back to this
/// folder as `extension_dir` when no php.ini sets one.
fn shipped_dir(brew: &Brew, version: &str) -> Option<PathBuf> {
    let api = php_config(brew, version, "--extension-dir").ok()?;
    let api = Path::new(&api).file_name()?.to_owned();
    let dir = keg_prefix(brew, version).ok()?.join("lib/php").join(api);
    dir.is_dir().then_some(dir)
}

/// The module file for `name`, when the PHP formula ships one.
fn shipped_so(brew: &Brew, version: &str, name: &str) -> Option<PathBuf> {
    let so = shipped_dir(brew, version)?.join(format!("{name}.so"));
    so.is_file().then_some(so)
}

/// Modules the PHP formula ships but that aren't loaded. Normally the formula's
/// post-install enables them; when that never ran (seen with shivammathur/php
/// on a fresh Mac) intl and even OPcache sit there unused.
pub fn shipped_unloaded(brew: &Brew, version: &str) -> Vec<String> {
    let Some(dir) = shipped_dir(brew, version) else {
        return Vec::new();
    };
    let Ok(loaded) = list(brew, version) else {
        return Vec::new();
    };
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().to_string();
            file.strip_suffix(".so").map(str::to_string)
        })
        .filter(|n| !loaded.iter().any(|m| same_module(m, n)))
        .collect();
    names.sort();
    names
}

/// Enable an extension through reeve's `conf.d/ext-<name>.ini`, by absolute
/// path: the PHP's runtime `extension_dir` isn't always the folder the module
/// sits in (without a php.ini it is `<keg>/lib/php/<api>`, while pecl and
/// `make install` use `pecl/<api>`). Any older line for it is replaced.
fn enable(brew: &Brew, version: &str, name: &str, so: &Path) -> Result<()> {
    strip_extension_lines(brew, version, name)?;
    let conf_d = brew.etc("php").join(version).join("conf.d");
    fs::create_dir_all(&conf_d)
        .with_context(|| format!("Failed to create {}", conf_d.display()))?;
    let ini = conf_d.join(format!("ext-{name}.ini"));
    let directive = if name == "opcache" || name == "xdebug" {
        "zend_extension"
    } else {
        "extension"
    };
    fs::write(
        &ini,
        format!("[{name}]\n{directive}=\"{}\"\n", so.display()),
    )
    .with_context(|| format!("Failed to write {}", ini.display()))
}

/// The installed PHP keg for a version, following [`keg`] so a series served by
/// Homebrew's unversioned `php` resolves too.
fn keg_prefix(brew: &Brew, version: &str) -> Result<PathBuf> {
    match keg(brew, version) {
        Keg::Pinned { prefix, .. } | Keg::Floating { prefix, .. } => Ok(prefix),
        Keg::Missing => bail!("PHP {version} is not installed"),
    }
}

/// One `php-config` value for a version, e.g. `--version` or `--extension-dir`.
fn php_config(brew: &Brew, version: &str, flag: &str) -> Result<String> {
    let bin = keg_prefix(brew, version)?.join("bin/php-config");
    let out = Command::new(&bin)
        .arg(flag)
        .output()
        .with_context(|| format!("Failed to run {} {flag}", bin.display()))?;
    if !out.status.success() {
        bail!("{} {flag} failed", bin.display());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Building any extension needs autoconf (phpize) and pkg-config, plus a
/// compiler from the Command Line Tools.
fn ensure_build_tools(brew: &Brew) -> Result<()> {
    for f in ["autoconf", "pkgconf"] {
        if !brew.is_installed(f) && !(f == "pkgconf" && brew.is_installed("pkg-config")) {
            println!("Installing {f} (needed to build PHP extensions)…");
            brew.install(f)?;
        }
    }
    Ok(())
}

/// A build step with Homebrew's tools reachable. phpize/pecl shell out to
/// `autoconf`, `m4`, `make` by bare name, and under a PATH-less environment
/// (SSH, launchd) those aren't found, so put the brew bin dir on PATH and point
/// PHP_AUTOCONF at the absolute binary.
fn build_command(brew: &Brew, program: &Path) -> Command {
    let brew_bin = brew.prefix.join("bin");
    let path = format!(
        "{}:{}",
        brew_bin.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into())
    );
    let mut cmd = Command::new(program);
    cmd.env("PATH", path)
        .env("PHP_AUTOCONF", brew_bin.join("autoconf"))
        .env("PHP_AUTOHEADER", brew_bin.join("autoheader"));
    cmd
}

/// Run a build step in `dir`, failing with the step's name.
fn run_step(mut cmd: Command, dir: &Path, step: &str) -> Result<()> {
    let status = cmd
        .current_dir(dir)
        .status()
        .with_context(|| format!("Failed to run {step}"))?;
    if !status.success() {
        bail!("{step} failed");
    }
    Ok(())
}

/// Build a bundled extension from the php-src release matching the installed
/// PHP and install it into that PHP's extension dir, enabled through
/// `conf.d/ext-<name>.ini`. Returns false when that release doesn't contain
/// the extension (it has moved to PECL), so the caller can use pecl instead.
fn build_bundled(brew: &Brew, version: &str, name: &str) -> Result<bool> {
    let work =
        std::env::temp_dir().join(format!("reeve-ext-{name}-{version}-{}", std::process::id()));
    let result = (|| -> Result<bool> {
        let Some(src) = compile_bundled(brew, version, name, &work)? else {
            return Ok(false);
        };
        if let Some(dir) = ensure_pecl_link(brew, version)? {
            println!("Linked {} to Homebrew's shared pecl folder", dir.display());
        }
        let mut install = build_command(brew, Path::new("make"));
        install.arg("install");
        run_step(install, &src, "make install")?;
        // Through the pecl link this resolves to Homebrew's shared folder, a
        // path that survives the next `brew upgrade`.
        let so =
            Path::new(&php_config(brew, version, "--extension-dir")?).join(format!("{name}.so"));
        let so = so.canonicalize().unwrap_or(so);
        enable(brew, version, name, &so)?;
        Ok(true)
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

/// Compile a bundled extension in `work` without installing it, returning the
/// source dir (`modules/<name>.so` is the result), or None when the matching
/// php-src release doesn't contain it.
fn compile_bundled(brew: &Brew, version: &str, name: &str, work: &Path) -> Result<Option<PathBuf>> {
    let full = php_config(brew, version, "--version")?;
    let prefix = keg_prefix(brew, version)?;
    ensure_build_tools(brew)?;
    let (deps, with_flag) = source_deps(name);
    for dep in deps {
        if !brew.is_installed(dep) {
            println!("Installing {dep} (needed to build {name})…");
            brew.install(dep)?;
        }
    }

    let _ = fs::remove_dir_all(work);
    fs::create_dir_all(work).with_context(|| format!("Failed to create {}", work.display()))?;
    let Some(src) = fetch_ext_source(work, &full, name)? else {
        return Ok(None);
    };
    println!("Building {name} for PHP {version} from php-src {full}…");

    // Keg-only libraries only reach configure through these.
    let mut pkg_config: Vec<String> = deps
        .iter()
        .map(|d| brew.opt(d).join("lib/pkgconfig"))
        .filter(|p| p.is_dir())
        .map(|p| p.display().to_string())
        .collect();
    if let Ok(existing) = std::env::var("PKG_CONFIG_PATH") {
        pkg_config.push(existing);
    }
    // PHP 7's sources predate two newer defaults: clang now compiles C as C23,
    // which rejects their old-style function definitions, and current ICU
    // headers need C++17 where PHP 7's intl asks for C++11. PHP 8 builds with
    // the defaults, so they are left alone there.
    let legacy = full.starts_with("7.");
    let step = |program: &Path| {
        let mut cmd = build_command(brew, program);
        cmd.env("PKG_CONFIG_PATH", pkg_config.join(":"));
        if legacy {
            for (var, std) in [("CFLAGS", "-std=gnu17"), ("CXXFLAGS", "-std=c++17")] {
                let mut flags = std::env::var(var).unwrap_or_default();
                flags.push(' ');
                flags.push_str(std);
                cmd.env(var, flags.trim());
            }
        }
        cmd
    };
    run_step(step(&prefix.join("bin/phpize")), &src, "phpize")?;
    let mut configure = step(&src.join("configure"));
    configure.arg(format!(
        "--with-php-config={}",
        prefix.join("bin/php-config").display()
    ));
    if let (Some(flag), Some(dep)) = (with_flag, deps.first()) {
        configure.arg(format!("{flag}={}", brew.opt(dep).display()));
    }
    run_step(configure, &src, "configure")?;
    let jobs = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut make = step(Path::new("make"));
    make.arg(format!("-j{jobs}"));
    run_step(make, &src, "make")?;
    Ok(Some(src))
}

/// Download php-src `full` (e.g. 8.4.28) and extract just `ext/<name>` into
/// `work`. php.net carries every release; GitHub's tag archive is the fallback.
/// Returns None when that release has no such extension.
fn fetch_ext_source(work: &Path, full: &str, name: &str) -> Result<Option<PathBuf>> {
    let sources = [
        (
            format!("https://www.php.net/distributions/php-{full}.tar.xz"),
            format!("php-{full}"),
        ),
        (
            format!("https://github.com/php/php-src/archive/refs/tags/php-{full}.tar.gz"),
            format!("php-src-php-{full}"),
        ),
    ];
    let archive = work.join("php-src.tar");
    for (url, top) in &sources {
        let got = Command::new("curl")
            .args(["-fsSL", "--retry", "2", "-o"])
            .arg(&archive)
            .arg(url)
            .status()
            .context("Failed to run curl")?;
        if !got.success() {
            continue;
        }
        let member = format!("{top}/ext/{name}");
        let out = Command::new("tar")
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(work)
            .arg(&member)
            .output()
            .context("Failed to run tar")?;
        let dir = work.join(&member);
        if out.status.success() && dir.join("config.m4").is_file() {
            return Ok(Some(dir));
        }
        return Ok(None);
    }
    bail!(
        "couldn't download the php-src {full} release (tried php.net and GitHub); \
         a development build has no source release to build {name} from"
    )
}

/// Give a PHP keg the `pecl` link Homebrew core's `php` formula creates:
/// `<keg>/pecl` -> `<brew>/lib/php/pecl`. `php-config --extension-dir` points
/// inside the keg (`…/Cellar/php@8.4/8.4.28/pecl/20240924`), so without the
/// link an extension lands in that one Cellar version and the next
/// `brew upgrade` drops it. Some taps' formulae skip the link. Only a missing
/// `pecl` is linked; an existing folder is left alone. Returns the path linked.
pub fn ensure_pecl_link(brew: &Brew, version: &str) -> Result<Option<PathBuf>> {
    let ext_dir = PathBuf::from(php_config(brew, version, "--extension-dir")?);
    let Some(pecl) = ext_dir.parent() else {
        return Ok(None);
    };
    if pecl.file_name() != Some(std::ffi::OsStr::new("pecl")) || pecl.symlink_metadata().is_ok() {
        return Ok(None);
    }
    let shared = brew.prefix.join("lib/php/pecl");
    fs::create_dir_all(&shared)
        .with_context(|| format!("Failed to create {}", shared.display()))?;
    std::os::unix::fs::symlink(&shared, pecl)
        .with_context(|| format!("Failed to link {}", pecl.display()))?;
    Ok(Some(pecl.to_path_buf()))
}

/// Extensions a version's ini files ask for that PHP can't load, from its
/// startup warnings ("Unable to load dynamic library 'intl'"). Typically a
/// library the extension was built against was upgraded or removed (a new
/// `icu4c` for intl), or the keg moved and its extension dir went with it.
pub fn failed_to_load(brew: &Brew, version: &str) -> Vec<String> {
    let Ok(prefix) = keg_prefix(brew, version) else {
        return Vec::new();
    };
    let Ok(out) = Command::new(prefix.join("bin/php")).arg("-v").output() else {
        return Vec::new();
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_load_failures(&text)
}

fn parse_load_failures(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.split("Unable to load dynamic library '").nth(1) else {
            continue;
        };
        let Some(lib) = rest.split('\'').next() else {
            continue;
        };
        // The ini may name a path or a file (`/x/intl.so`); report the name.
        let file = lib.rsplit('/').next().unwrap_or(lib);
        let name = file.strip_suffix(".so").unwrap_or(file).to_string();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// reeve's own conf.d file keeping Xdebug off for command-line PHP. The `zz-`
/// prefix sorts it after Homebrew's `ext-xdebug.ini`, so its value wins.
const CLI_XDEBUG_INI: &str = "zz-reeve-xdebug.ini";

const CLI_XDEBUG_BODY: &str = "\
; Written by reeve and rewritten on every FPM (re)start; edits are overwritten.
; Keeps Xdebug off for command-line PHP. Homebrew's ext-xdebug.ini sets
; xdebug.mode=debug, which would otherwise slow every CLI script down (about
; 7x on function calls). Web requests are unaffected: reeve sets their mode on
; the FPM master, see `reeve xdebug`. To debug a single CLI run:
;   XDEBUG_MODE=debug XDEBUG_SESSION=1 php script.php
[xdebug]
xdebug.mode = \"off\"
";

/// Keep Xdebug off for a version's command-line PHP while Xdebug is installed
/// for it, and drop reeve's override once it isn't. FPM is unaffected either
/// way: its `-d xdebug.mode` startup define outranks every ini file.
pub fn sync_cli_xdebug_ini(brew: &Brew, version: &str) -> Result<()> {
    let path = brew
        .etc("php")
        .join(version)
        .join("conf.d")
        .join(CLI_XDEBUG_INI);
    let declared = ini_files(brew, version).iter().any(|f| {
        fs::read_to_string(f).is_ok_and(|c| c.lines().any(|l| is_extension_line(l, "xdebug")))
    });
    if !declared {
        if path.exists() {
            fs::remove_file(&path)
                .with_context(|| format!("Failed to remove {}", path.display()))?;
        }
        return Ok(());
    }
    if fs::read_to_string(&path).is_ok_and(|c| c == CLI_XDEBUG_BODY) {
        return Ok(());
    }
    fs::write(&path, CLI_XDEBUG_BODY).with_context(|| format!("Failed to write {}", path.display()))
}

/// All ini files that could declare an extension for a version: php.ini + conf.d.
fn ini_files(brew: &Brew, version: &str) -> Vec<PathBuf> {
    let base = brew.etc("php").join(version);
    let mut files = vec![base.join("php.ini")];
    if let Ok(rd) = fs::read_dir(base.join("conf.d")) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "ini") {
                files.push(e.path());
            }
        }
    }
    files
}

/// Is this a (non-commented) `extension=`/`zend_extension=` line for `name`?
fn is_extension_line(line: &str, name: &str) -> bool {
    let t = line.trim();
    if t.starts_with(';') {
        return false;
    }
    let lower = t.to_lowercase();
    (lower.starts_with("extension") || lower.starts_with("zend_extension"))
        && lower.contains(&name.to_lowercase())
}

/// Remove any `extension=<name>` lines from a version's ini files.
fn strip_extension_lines(brew: &Brew, version: &str, name: &str) -> Result<()> {
    for f in ini_files(brew, version) {
        let Ok(content) = fs::read_to_string(&f) else {
            continue;
        };
        let kept: Vec<&str> = content
            .lines()
            .filter(|l| !is_extension_line(l, name))
            .collect();
        if kept.len() == content.lines().count() {
            continue;
        }
        // A conf.d file left with nothing but blanks and comments was only
        // there for this extension (reeve's own `ext-<name>.ini`, say).
        let empty = kept.iter().all(|l| {
            let l = l.trim();
            l.is_empty() || l.starts_with(';') || l.starts_with('[')
        });
        if empty && f.parent().is_some_and(|d| d.ends_with("conf.d")) {
            fs::remove_file(&f).with_context(|| format!("Failed to remove {}", f.display()))?;
        } else {
            fs::write(&f, format!("{}\n", kept.join("\n")))
                .with_context(|| format!("Failed to update {}", f.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds bundled extensions from php-src for installed PHP versions and
    /// loads each result with `php -d extension=…`, installing nothing. Needs
    /// Homebrew PHP and network access, so it only runs on request:
    /// `REEVE_EXT_BUILD="8.4:intl 8.3:gmp" cargo test -- --ignored builds_bundled`
    #[test]
    #[ignore]
    fn builds_bundled_extensions_from_php_src() {
        let brew = Brew::detect().unwrap();
        let wanted = std::env::var("REEVE_EXT_BUILD").unwrap_or_else(|_| "8.4:intl".into());
        for pair in wanted.split_whitespace() {
            let (version, name) = pair.split_once(':').unwrap();
            let work = std::env::temp_dir().join(format!("reeve-ext-test-{name}-{version}"));
            let src = compile_bundled(&brew, version, name, &work)
                .unwrap_or_else(|e| panic!("{pair}: {e:#}"))
                .unwrap_or_else(|| panic!("{pair}: not in php-src"));
            let so = src.join(format!("modules/{name}.so"));
            let out = Command::new(keg_prefix(&brew, version).unwrap().join("bin/php"))
                .args(["-n", "-d"])
                .arg(format!("extension={}", so.display()))
                .args([
                    "-r",
                    &format!("echo extension_loaded('{name}') ? 'ok' : 'missing';"),
                ])
                .output()
                .unwrap();
            // A PHP with it compiled in warns "already loaded" first; the build
            // is still good.
            let said = String::from_utf8_lossy(&out.stdout);
            let last = said.lines().last().unwrap_or_default();
            assert_eq!(
                last,
                "ok",
                "{pair}: {said}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            fs::remove_dir_all(&work).ok();
        }
    }

    #[test]
    fn opcache_matches_its_module_name() {
        assert!(same_module("Zend OPcache", "opcache"));
        assert!(same_module("intl", "INTL"));
        assert!(!same_module("Zend OPcache", "intl"));
    }

    #[test]
    fn startup_warnings_name_the_extensions_that_failed() {
        let out = "PHP Warning:  PHP Startup: Unable to load dynamic library 'intl' (tried: /x/pecl/20240924/intl (dlopen(…): no such file), /x/pecl/20240924/intl.so (dlopen(/x/pecl/20240924/intl.so, 0x0009): Library not loaded: /opt/homebrew/opt/icu4c@79/lib/libicuio.79.dylib)) in Unknown on line 0
Warning: PHP Startup: Unable to load dynamic library '/x/pecl/20240924/redis.so' (tried: …) in Unknown on line 0
PHP Warning:  PHP Startup: Unable to load dynamic library 'intl' (tried: …) in Unknown on line 0
PHP 8.4.28 (cli) (built: Nov 20 2026 10:00:00) (NTS)";
        assert_eq!(parse_load_failures(out), vec!["intl", "redis"]);
        assert!(parse_load_failures("PHP 8.4.28 (cli)").is_empty());
    }

    #[test]
    fn bundled_extensions_name_their_keg_only_libraries() {
        // intl is in php-src, and its ICU is keg-only: configure only finds it
        // through PKG_CONFIG_PATH.
        assert!(BUNDLED.contains(&"intl"));
        assert_eq!(source_deps("intl"), (&["icu4c"][..], None));
        assert_eq!(source_deps("gmp").1, Some("--with-gmp"));
        // PECL-only extensions still go to pecl.
        for pecl in ["redis", "xdebug", "imagick", "apcu", "opcache"] {
            assert!(!BUNDLED.contains(&pecl), "{pecl}");
        }
    }

    #[test]
    fn removing_an_extension_drops_its_own_conf_d_file() {
        let root = std::env::temp_dir().join(format!("reeve-ext-strip-{}", std::process::id()));
        let conf_d = root.join("etc/php/8.4/conf.d");
        fs::create_dir_all(&conf_d).unwrap();
        let brew = Brew {
            prefix: root.clone(),
        };
        let ours = conf_d.join("ext-intl.ini");
        fs::write(&ours, "[intl]\nextension=intl\n").unwrap();
        let shared = conf_d.join("other.ini");
        fs::write(&shared, "extension=intl\nmemory_limit=1G\n").unwrap();
        strip_extension_lines(&brew, "8.4", "intl").unwrap();
        assert!(!ours.exists());
        assert_eq!(fs::read_to_string(&shared).unwrap(), "memory_limit=1G\n");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn cli_xdebug_override_follows_whether_xdebug_is_installed() {
        let root = std::env::temp_dir().join(format!("reeve-xdebug-ini-{}", std::process::id()));
        let conf_d = root.join("etc/php/8.3/conf.d");
        fs::create_dir_all(&conf_d).unwrap();
        let brew = Brew {
            prefix: root.clone(),
        };
        let ours = conf_d.join(CLI_XDEBUG_INI);

        // No Xdebug declared: nothing written.
        sync_cli_xdebug_ini(&brew, "8.3").unwrap();
        assert!(!ours.exists());

        // Homebrew's ini loads Xdebug in debug mode: reeve's override appears.
        let ext = conf_d.join("ext-xdebug.ini");
        fs::write(
            &ext,
            "[xdebug]\nzend_extension=\"xdebug.so\"\nxdebug.mode=debug\n",
        )
        .unwrap();
        sync_cli_xdebug_ini(&brew, "8.3").unwrap();
        assert_eq!(fs::read_to_string(&ours).unwrap(), CLI_XDEBUG_BODY);
        // It must sort after the file it overrides.
        assert!(CLI_XDEBUG_INI > "ext-xdebug.ini");

        // A commented-out load doesn't count, and the override goes away.
        fs::write(&ext, ";zend_extension=\"xdebug.so\"\n").unwrap();
        sync_cli_xdebug_ini(&brew, "8.3").unwrap();
        assert!(!ours.exists());

        fs::remove_dir_all(&root).ok();
    }
}
