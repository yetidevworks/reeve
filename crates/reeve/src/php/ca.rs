//! Make Homebrew's PHP trust reeve's local CA.
//!
//! `reeve ssl trust` installs the mkcert root into the system trust store, which
//! browsers and the system `curl` read. Homebrew's PHP doesn't: it links
//! Homebrew's OpenSSL, which reads its own bundle (`etc/openssl@N/cert.pem`). So
//! `file_get_contents('https://app.test/')` or a cURL call from PHP to another
//! local site failed certificate verification, on macOS and Linux alike.
//!
//! The fix leaves Homebrew's files alone (brew rewrites `cert.pem` on upgrade).
//! For each PHP version reeve writes a bundle into its own config dir — PHP's
//! default CA file with the mkcert root appended — and a `conf.d` file pointing
//! `openssl.cafile` and `curl.cainfo` at it. Both FPM and command-line PHP read
//! `conf.d`, so web requests and `bin/` scripts are covered. The ini only exists
//! while the CA is trusted system-wide, so `ssl untrust` takes PHP back to its
//! defaults too.

use crate::brew::Brew;
use crate::paths;
use crate::ssl;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// reeve's conf.d file for the CA settings. `zz-` sorts it after Homebrew's own
/// files, so its values win.
pub const CA_INI: &str = "zz-reeve-ca.ini";

/// The conf.d file for a version.
fn ini_path(brew: &Brew, version: &str) -> PathBuf {
    brew.etc("php").join(version).join("conf.d").join(CA_INI)
}

/// The bundle reeve maintains for a version, e.g. `<config>/ca/php83.pem`.
pub fn bundle_path(version: &str) -> Result<PathBuf> {
    Ok(paths::config_dir()?
        .join("ca")
        .join(format!("php{}.pem", version.replace('.', ""))))
}

/// The CA file PHP uses when nothing overrides it: the bundle of the OpenSSL it
/// was built against. Asked of PHP itself (with no ini files, so reeve's own
/// override can't answer) because versions may link different OpenSSL kegs.
fn default_cert_file(php_bin: &Path) -> Option<PathBuf> {
    let out = Command::new(php_bin)
        .args([
            "-n",
            "-r",
            "echo openssl_get_cert_locations()['default_cert_file'] ?? '';",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// The bundle: PHP's default CAs, then the mkcert root.
fn render_bundle(base: &str, root: &str) -> String {
    format!(
        "{}\n\n# reeve: local development CA (mkcert), appended by reeve\n{}\n",
        base.trim_end(),
        root.trim()
    )
}

/// The conf.d file pointing PHP at a bundle. The path is quoted because the
/// macOS config dir (`Application Support`) has a space in it.
fn render_ini(bundle: &Path) -> String {
    let p = bundle.display();
    format!(
        "; Written by reeve; edits are overwritten.\n\
         ; Lets PHP verify HTTPS to local sites: the bundle below is PHP's default\n\
         ; CA file with reeve's local CA (mkcert) appended. reeve refreshes it\n\
         ; whenever this version's FPM starts, and removes this file if you run\n\
         ; `reeve ssl untrust`.\n\
         openssl.cafile = \"{p}\"\n\
         curl.cainfo = \"{p}\"\n"
    )
}

/// Write `path` only when its content differs. Returns whether it changed.
fn write_if_changed(path: &Path, content: &str) -> Result<bool> {
    if fs::read_to_string(path).is_ok_and(|c| c == content) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    }
    fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(true)
}

/// The filesystem half of [`sync`], kept free of brew and PHP lookups so it can
/// be tested. With both a `base` CA file and a trusted `root`, writes the bundle
/// and the ini; otherwise removes the ini (the bundle is harmless on its own).
/// Returns whether the ini changed, which is what needs an FPM restart: PHP
/// reads the bundle afresh on each connection, but the ini only at startup.
fn sync_files(ini: &Path, bundle: &Path, base: Option<&Path>, root: Option<&Path>) -> Result<bool> {
    let contents = match (base, root) {
        (Some(base), Some(root)) => fs::read_to_string(base)
            .ok()
            .zip(fs::read_to_string(root).ok()),
        _ => None,
    };
    let Some((base, root)) = contents else {
        if ini.exists() {
            fs::remove_file(ini).with_context(|| format!("Failed to remove {}", ini.display()))?;
            return Ok(true);
        }
        return Ok(false);
    };
    write_if_changed(bundle, &render_bundle(&base, &root))?;
    write_if_changed(ini, &render_ini(bundle))
}

/// Bring a version's CA settings in line with the system trust store. Returns
/// whether its conf.d file changed (FPM needs a restart to see that).
pub fn sync(brew: &Brew, version: &str) -> Result<bool> {
    let root = ssl::ca_cert(brew)
        .ok()
        .filter(|r| r.exists() && ssl::is_trusted(brew));
    let base = super::keg(brew, version)
        .prefix()
        .and_then(|p| default_cert_file(&p.join("bin/php")))
        .filter(|b| b.exists());
    sync_files(
        &ini_path(brew, version),
        &bundle_path(version)?,
        base.as_deref(),
        root.as_deref(),
    )
}

/// Does this version's PHP trust the local CA? True when reeve's ini is in place
/// and its bundle carries the current mkcert root.
pub fn php_trusts_ca(brew: &Brew, version: &str) -> bool {
    let Ok(root) = ssl::ca_cert(brew).and_then(|r| Ok(fs::read_to_string(r)?)) else {
        return false;
    };
    let Ok(bundle) = bundle_path(version) else {
        return false;
    };
    ini_path(brew, version).exists()
        && fs::read_to_string(bundle).is_ok_and(|b| b.contains(root.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "-----BEGIN CERTIFICATE-----\nREEVE\n-----END CERTIFICATE-----\n";
    const BASE: &str = "-----BEGIN CERTIFICATE-----\nPUBLIC\n-----END CERTIFICATE-----\n";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("reeve-ca-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("conf.d")).unwrap();
        dir
    }

    #[test]
    fn writes_bundle_and_ini_when_trusted_and_removes_ini_when_not() {
        let dir = scratch("sync");
        let (base, root) = (dir.join("cert.pem"), dir.join("rootCA.pem"));
        fs::write(&base, BASE).unwrap();
        fs::write(&root, ROOT).unwrap();
        let ini = dir.join("conf.d").join(CA_INI);
        let bundle = dir.join("Application Support/ca/php83.pem");

        // Trusted: both files appear, and the ini change is reported.
        assert!(sync_files(&ini, &bundle, Some(&base), Some(&root)).unwrap());
        let b = fs::read_to_string(&bundle).unwrap();
        assert!(b.starts_with(BASE.trim_end()), "public CAs come first");
        assert!(b.contains("REEVE"), "the mkcert root is appended");
        let i = fs::read_to_string(&ini).unwrap();
        assert!(i.contains(&format!("openssl.cafile = \"{}\"", bundle.display())));
        assert!(i.contains(&format!("curl.cainfo = \"{}\"", bundle.display())));

        // Nothing changed: no restart needed.
        assert!(!sync_files(&ini, &bundle, Some(&base), Some(&root)).unwrap());

        // Homebrew refreshed its CAs: the bundle follows, the ini doesn't change.
        fs::write(&base, format!("{BASE}NEW\n")).unwrap();
        assert!(!sync_files(&ini, &bundle, Some(&base), Some(&root)).unwrap());
        assert!(fs::read_to_string(&bundle).unwrap().contains("NEW"));

        // Untrusted (no root): the ini goes away so PHP is back on its defaults.
        assert!(sync_files(&ini, &bundle, Some(&base), None).unwrap());
        assert!(!ini.exists());
        assert!(!sync_files(&ini, &bundle, Some(&base), None).unwrap());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_default_ca_file_never_leaves_php_with_only_the_local_root() {
        let dir = scratch("nobase");
        let root = dir.join("rootCA.pem");
        fs::write(&root, ROOT).unwrap();
        let ini = dir.join("conf.d").join(CA_INI);
        let bundle = dir.join("ca/php83.pem");
        // Pointing PHP at a bundle holding only reeve's root would break every
        // public HTTPS call, so without a base file nothing is written.
        assert!(!sync_files(&ini, &bundle, Some(&dir.join("absent.pem")), Some(&root)).unwrap());
        assert!(!ini.exists() && !bundle.exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ini_sorts_after_homebrew_files() {
        assert!(CA_INI > "ext-opcache.ini" && CA_INI > "ext-xdebug.ini");
    }
}
