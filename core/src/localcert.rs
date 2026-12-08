
//! Adobe requires an https redirect for public (PKCE) clients, so the sign-in
//! callback is served on https://localhost. Like mkcert, FioTransfer creates a
//! small local certificate authority that macOS trusts once; browsers then
//! accept the localhost certificate it signs. The CA is name-constrained to
//! localhost, so even its private key can't mint certificates for other sites.

use std::path::{Path, PathBuf};

use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, Issuer,
    KeyPair, KeyUsagePurpose, NameConstraints, SanType,
};

use crate::config;

fn pem_file(name: &str) -> PathBuf {
    config::dir().join(name)
}

const OLD_CA_FILE: &str = "local-ca-old.pem";
/// Written next to the CA once it carries the name constraints; its absence
/// means the CA came from an earlier build and must be replaced.
const CA_MARKER: &str = "local-ca-v2";

fn ca_params() -> Result<CertificateParams, String> {
    let mut p = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
    p.distinguished_name = DistinguishedName::new();
    p.distinguished_name.push(DnType::CommonName, format!("FioTransfer Local CA ({})", fiotransfer_sys::platform::hostname()));
    p.distinguished_name.push(DnType::OrganizationName, "FioTransfer");
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.name_constraints = Some(NameConstraints {
        // As the Go app's CA: localhost and the loopback addresses only, so
        // even its key can't sign for another site or address.
        permitted_subtrees: vec![
            GeneralSubtree::DnsName("localhost".to_string()),
            GeneralSubtree::IpAddress(CidrSubnet::V4([127, 0, 0, 0], [255, 0, 0, 0])),
            GeneralSubtree::IpAddress(CidrSubnet::V6(std::net::Ipv6Addr::LOCALHOST.octets(), [0xff; 16])),
        ],
        excluded_subtrees: vec![],
    });
    Ok(p)
}

/// Loads or creates the local certificate authority: its PEM and its key.
fn local_ca() -> Result<(String, KeyPair), String> {
    let cert_path = pem_file("local-ca.pem");
    let key_path = pem_file("local-ca-key.pem");
    let marker = config::dir().join(CA_MARKER);
    if marker.exists() {
        if let (Ok(cert_text), Ok(key_text)) = (std::fs::read_to_string(&cert_path), std::fs::read_to_string(&key_path)) {
            if let Ok(key) = KeyPair::from_pem(&key_text) {
                return Ok((cert_text, key));
            }
        }
    } else if cert_path.exists() {
        // A CA from an earlier build (the Go app's too, which wrote no marker):
        // replace it, and leave the file for trust_local_cert to remove from
        // the keychain.
        let _ = std::fs::rename(&cert_path, pem_file(OLD_CA_FILE));
    }
    // The localhost certificate is signed by the CA being replaced. It still
    // verifies until trust_local_cert untrusts that CA, and then the browser
    // would refuse it.
    let _ = std::fs::remove_file(pem_file("localhost.pem"));
    let _ = std::fs::remove_file(pem_file("localhost-key.pem"));

    let key = KeyPair::generate().map_err(|e| e.to_string())?;
    let cert = ca_params()?.self_signed(&key).map_err(|e| e.to_string())?;
    std::fs::write(&key_path, key.serialize_pem()).map_err(|e| e.to_string())?;
    std::fs::write(&cert_path, cert.pem()).map_err(|e| e.to_string())?;
    let _ = std::fs::write(&marker, b"1");
    Ok((cert.pem(), key))
}

pub struct LocalCert {
    pub config: std::sync::Arc<tokio_rustls::rustls::ServerConfig>,
    pub ca_path: PathBuf,
}

/// The localhost certificate (signed by the local CA) and the CA's PEM path.
pub fn local_cert() -> Result<LocalCert, String> {
    let (ca_pem, ca_key) = local_ca()?;
    let ca_path = pem_file("local-ca.pem");
    let cert_path = pem_file("localhost.pem");
    let key_path = pem_file("localhost-key.pem");

    let leaf_ok = || -> Option<(String, String)> {
        let c = std::fs::read_to_string(&cert_path).ok()?;
        let k = std::fs::read_to_string(&key_path).ok()?;
        if verify_cert(&cert_path.to_string_lossy(), "ssl", Some("localhost")) {
            Some((c, k))
        } else {
            None
        }
    };

    let (cert_pem, key_pem) = match leaf_ok() {
        Some(v) => v,
        None => {
            let (cp, kp) = mint_leaf(&ca_pem, &ca_key)?;
            std::fs::write(&cert_path, &cp).map_err(|e| e.to_string())?;
            std::fs::write(&key_path, &kp).map_err(|e| e.to_string())?;
            (cp, kp)
        }
    };
    Ok(LocalCert { config: server_config(&cert_pem, &key_pem)?, ca_path })
}

/// A localhost certificate and its key (PEM), signed by the CA. The issuer's
/// name is read from the CA as stored: `ca_params()` names it after today's
/// hostname, and a leaf naming another issuer doesn't chain to it.
fn mint_leaf(ca_pem: &str, ca_key: &KeyPair) -> Result<(String, String), String> {
    let issuer = Issuer::from_ca_cert_pem(ca_pem, ca_key).map_err(|e| e.to_string())?;
    let leaf_key = KeyPair::generate().map_err(|e| e.to_string())?;
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, "localhost");
    params.distinguished_name.push(DnType::OrganizationName, "FioTransfer");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.subject_alt_names = vec![
        SanType::DnsName("localhost".try_into().map_err(|e: rcgen::Error| e.to_string())?),
        SanType::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1))),
        SanType::IpAddress(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)),
    ];
    // Within Apple's 398-day limit for TLS certificates.
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(397);
    let cert = params.signed_by(&leaf_key, &issuer).map_err(|e| e.to_string())?;
    Ok((cert.pem(), leaf_key.serialize_pem()))
}

/// The callback server's TLS config. The crypto provider is named here:
/// reqwest 0.13 compiles in aws-lc-rs and the updater's reqwest 0.12 ring, and
/// with both rustls has no process default, so `ServerConfig::builder()`
/// panics (2.0.0 and 2.0.1 quit on every Sign in).
fn server_config(cert_pem: &str, key_pem: &str) -> Result<std::sync::Arc<tokio_rustls::rustls::ServerConfig>, String> {
    use tokio_rustls::rustls;
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|e| e.to_string())?;
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| e.to_string())?;
    Ok(std::sync::Arc::new(config))
}

/// Makes this machine's browsers trust the local CA, so they accept the
/// localhost page Adobe sends the sign-in back to. Without it the browser shows
/// a certificate warning instead of that page and the sign-in never comes back,
/// so an `Err` is a sentence for the user, said before the browser opens.
///
/// It can wait on the user (a password or a confirmation dialog): call it off
/// the async runtime.
pub fn trust_local_cert(ca_path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return trust_macos(ca_path);
    #[cfg(target_os = "windows")]
    return trust_windows(ca_path);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    return trust_nss(ca_path, &config::home_dir(), &NSS_WARNED);
}

#[cfg(target_os = "macos")]
const UNTRUSTED_MAC: &str = "FioTransfer's local certificate isn't trusted yet, so your browser would refuse to hand the sign-in back. Click Sign in again and enter your Mac password when macOS asks.";
#[cfg(target_os = "windows")]
const UNTRUSTED_WIN: &str = "FioTransfer's local certificate isn't trusted yet, so your browser would refuse to hand the sign-in back. Click Sign in again and choose Yes when Windows asks to install the certificate.";
const NSS_MISSING: &str = "FioTransfer can't make your browser trust its sign-in page without the NSS tools (sudo apt install libnss3-tools, or nss-tools on Fedora). Install them and click Sign in again. Or click Sign in again now and, when the browser warns about localhost, choose Advanced and continue to localhost.";
const NSS_FAILED: &str = "FioTransfer couldn't add its certificate to every browser on this computer. Click Sign in again; if the browser warns about localhost, choose Advanced and continue to localhost.";

/// macOS: the login keychain, one password prompt the first time.
#[cfg(target_os = "macos")]
fn trust_macos(ca_path: &Path) -> Result<(), String> {
    untrust(&pem_file("localhost-cert.pem"));
    untrust(&pem_file(OLD_CA_FILE));
    let ca = ca_path.to_string_lossy().into_owned();
    if verify_cert(&ca, "basic", None) {
        return Ok(());
    }
    let keychain = config::home_dir().join("Library").join("Keychains").join("login.keychain-db");
    let _ = std::process::Command::new("/usr/bin/security")
        .args(["add-trusted-cert", "-r", "trustRoot", "-k", &keychain.to_string_lossy(), &ca])
        .status();
    // The password prompt can be cancelled or refused: whether the trust took
    // is asked again, not read from the command's status.
    if verify_cert(&ca, "basic", None) {
        Ok(())
    } else {
        Err(UNTRUSTED_MAC.to_string())
    }
}

/// Windows: the current user's Trusted Root store, which Edge, Chrome and
/// Firefox read. Windows asks the user to confirm a new root; No refuses it.
#[cfg(target_os = "windows")]
fn trust_windows(ca_path: &Path) -> Result<(), String> {
    let pem = std::fs::read_to_string(ca_path).map_err(|e| e.to_string())?;
    let serial = ca_serial_hex(&pem).ok_or_else(|| "FioTransfer's local certificate can't be read".to_string())?;
    let in_store = || certutil_windows(&["-user", "-store", "Root", &serial]);
    if in_store() {
        return Ok(());
    }
    let _ = certutil_windows(&["-user", "-addstore", "Root", &ca_path.to_string_lossy()]);
    if in_store() {
        Ok(())
    } else {
        Err(UNTRUSTED_WIN.to_string())
    }
}

#[cfg(target_os = "windows")]
fn certutil_windows(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("certutil.exe"))
        .unwrap_or_else(|| PathBuf::from("certutil.exe"));
    let status = std::process::Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    matches!(status, Ok(st) if st.success())
}

/// The CA's serial number in hex, which `certutil -store` finds it by.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn ca_serial_hex(pem: &str) -> Option<String> {
    let (_, p) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).ok()?;
    let cert = p.parse_x509().ok()?;
    Some(cert.raw_serial().iter().map(|b| format!("{:02x}", b)).collect())
}

/// Whether the NSS tools were missing once already: the user has been told how
/// to get past the browser's warning, and the next Sign in goes ahead.
#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
static NSS_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Linux: browsers there don't read a system store. Chrome and Chromium read
/// ~/.pki/nssdb, and each Firefox profile has its own database; the CA goes
/// into each with NSS's `certutil`, as mkcert does it.
#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn trust_nss(ca_path: &Path, home: &Path, warned: &std::sync::atomic::AtomicBool) -> Result<(), String> {
    trust_nss_with(find_in_path("certutil"), ca_path, home, warned)
}

#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn trust_nss_with(certutil: Option<PathBuf>, ca_path: &Path, home: &Path, warned: &std::sync::atomic::AtomicBool) -> Result<(), String> {
    let Some(certutil) = certutil else {
        return warn_once(warned, NSS_MISSING);
    };
    let pem = std::fs::read_to_string(ca_path).map_err(|e| e.to_string())?;
    let nick = nss_nickname(&pem);
    let ca = ca_path.to_string_lossy().into_owned();
    let run = |args: &[&str]| {
        let status = std::process::Command::new(&certutil)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        matches!(status, Ok(st) if st.success())
    };
    // Chrome makes its database on first run; one that isn't there yet is made
    // now, so a Chrome installed later already trusts the CA.
    let shared = home.join(".pki").join("nssdb");
    if !shared.join("cert9.db").exists() && std::fs::create_dir_all(&shared).is_ok() {
        run(&["-d", &nss_dir(&shared), "-N", "--empty-password"]);
    }
    let dbs = nss_dbs(home);
    let trusted = dbs.iter().all(|db| {
        let d = nss_dir(db);
        run(&["-d", &d, "-L", "-n", &nick]) || run(&["-d", &d, "-A", "-t", "C,,", "-n", &nick, "-i", &ca])
    });
    if dbs.is_empty() || !trusted {
        return warn_once(warned, NSS_FAILED);
    }
    Ok(())
}

/// The first time, the sentence; after that, go ahead without the trust.
#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn warn_once(warned: &std::sync::atomic::AtomicBool, why: &str) -> Result<(), String> {
    if warned.swap(true, std::sync::atomic::Ordering::Relaxed) {
        Ok(())
    } else {
        Err(why.to_string())
    }
}

/// The NSS databases browsers read: Chrome's shared one (and the Chromium
/// snap's), and every Firefox profile of a deb, snap or flatpak install.
#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn nss_dbs(home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for db in [home.join(".pki").join("nssdb"), home.join("snap/chromium/current/.pki/nssdb")] {
        if db.join("cert9.db").exists() {
            out.push(db);
        }
    }
    for root in [".mozilla/firefox", "snap/firefox/common/.mozilla/firefox", ".var/app/org.mozilla.firefox/.mozilla/firefox"] {
        let Ok(entries) = std::fs::read_dir(home.join(root)) else { continue };
        let mut profiles: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.join("cert9.db").exists()).collect();
        profiles.sort();
        out.extend(profiles);
    }
    out
}

#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn nss_dir(db: &Path) -> String {
    format!("sql:{}", db.display())
}

/// The CA's name in an NSS database, unique to this CA: a replaced CA is added
/// under its own name instead of clashing with the old one.
#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn nss_nickname(pem: &str) -> String {
    use sha2::Digest;
    let sum = sha2::Sha256::digest(pem.trim().as_bytes());
    let short: String = sum.iter().take(4).map(|b| format!("{:02x}", b)).collect();
    format!("FioTransfer Local CA {}", short)
}

#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| p.is_file())
}

/// `security verify-cert`: macOS only. Elsewhere there is no such check, and a
/// leaf is minted fresh for each sign-in.
#[cfg(target_os = "macos")]
fn verify_cert(path: &str, policy: &str, host: Option<&str>) -> bool {
    let mut c = std::process::Command::new("/usr/bin/security");
    c.args(["verify-cert", "-c", path, "-p", policy]);
    if let Some(h) = host {
        c.args(["-s", h]);
    }
    c.arg("-q");
    matches!(c.status(), Ok(st) if st.success())
}

#[cfg(not(target_os = "macos"))]
fn verify_cert(_path: &str, _policy: &str, _host: Option<&str>) -> bool {
    false
}

/// Removes a certificate an earlier build installed (its trust setting and its
/// keychain entry, as Go's `untrust` did), then the file itself.
#[cfg(target_os = "macos")]
fn untrust(path: &std::path::Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let _ = std::process::Command::new("/usr/bin/security").args(["remove-trusted-cert", &path.to_string_lossy()]).status();
    // `delete-certificate -Z` takes the SHA-1 of the DER: the name alone would
    // also match today's CA, which carries the same one.
    if let Some(hash) = pem_sha1(&text) {
        let _ = std::process::Command::new("/usr/bin/security").args(["delete-certificate", "-Z", &hash]).status();
    }
    let _ = std::fs::remove_file(path);
}

/// The SHA-1 of a PEM certificate's DER, in hex, from `/usr/bin/shasum`.
#[cfg(target_os = "macos")]
fn pem_sha1(pem: &str) -> Option<String> {
    use base64::Engine;
    use std::io::Write;
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body.trim()).ok()?;
    let mut child = std::process::Command::new("/usr/bin/shasum")
        .args(["-a", "1"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(&der).ok()?;
    let out = child.wait_with_output().ok()?;
    let hex = String::from_utf8_lossy(&out.stdout).split_whitespace().next()?.to_string();
    (hex.len() == 40).then_some(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    // What Sign in builds, for a CA made under another hostname (and with its
    // name in the Go app's order): the leaf names that CA as its issuer, and
    // the config builds without a process-level crypto provider.
    #[test]
    fn a_leaf_from_a_stored_ca_serves() {
        let ca_key = KeyPair::generate().unwrap();
        let mut p = ca_params().unwrap();
        p.distinguished_name = DistinguishedName::new();
        p.distinguished_name.push(DnType::OrganizationName, "FioTransfer");
        p.distinguished_name.push(DnType::CommonName, "FioTransfer Local CA (old-name.local)");
        let ca_pem = p.self_signed(&ca_key).unwrap().pem();
        let (cert_pem, key_pem) = mint_leaf(&ca_pem, &ca_key).unwrap();

        let (_, ca) = x509_parser::pem::parse_x509_pem(ca_pem.as_bytes()).unwrap();
        let ca = ca.parse_x509().unwrap();
        let (_, leaf) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes()).unwrap();
        let leaf = leaf.parse_x509().unwrap();
        assert_eq!(leaf.issuer().as_raw(), ca.subject().as_raw());

        assert!(tokio_rustls::rustls::crypto::CryptoProvider::get_default().is_none());
        server_config(&cert_pem, &key_pem).unwrap();
    }

    #[test]
    fn the_windows_store_finds_the_ca_by_its_serial() {
        let key = KeyPair::generate().unwrap();
        let pem = ca_params().unwrap().self_signed(&key).unwrap().pem();
        let (_, p) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).unwrap();
        let raw = p.parse_x509().unwrap().raw_serial().to_vec();
        let hex = ca_serial_hex(&pem).unwrap();
        assert_eq!(hex.len(), raw.len() * 2);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "{hex}");
    }

    #[test]
    fn each_ca_has_its_own_nss_name() {
        let a = ca_params().unwrap().self_signed(&KeyPair::generate().unwrap()).unwrap().pem();
        let b = ca_params().unwrap().self_signed(&KeyPair::generate().unwrap()).unwrap().pem();
        assert_eq!(nss_nickname(&a), nss_nickname(&a), "the same CA, the same name");
        assert_ne!(nss_nickname(&a), nss_nickname(&b));
        assert!(nss_nickname(&a).starts_with("FioTransfer Local CA "));
    }

    #[test]
    fn the_browsers_nss_databases_are_found() {
        let home = std::env::temp_dir().join(format!("fio-nss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let db = |rel: &str| {
            let d = home.join(rel);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("cert9.db"), b"").unwrap();
            d
        };
        let chrome = db(".pki/nssdb");
        let firefox = db(".mozilla/firefox/abc.default-release");
        let snap = db("snap/firefox/common/.mozilla/firefox/xyz.default");
        // A profile folder without a database is not a profile.
        std::fs::create_dir_all(home.join(".mozilla/firefox/Crash Reports")).unwrap();
        let found = nss_dbs(&home);
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(found, vec![chrome, firefox, snap]);
    }

    #[test]
    fn missing_nss_tools_are_said_once_then_sign_in_goes_ahead() {
        let warned = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(warn_once(&warned, NSS_MISSING), Err(NSS_MISSING.to_string()));
        assert_eq!(warn_once(&warned, NSS_MISSING), Ok(()));
    }

    #[test]
    fn without_certutil_the_first_sign_in_explains_the_tools() {
        let warned = std::sync::atomic::AtomicBool::new(false);
        let res = trust_nss_with(None, Path::new("/nonexistent/ca.pem"), Path::new("/nonexistent"), &warned);
        assert_eq!(res, Err(NSS_MISSING.to_string()));
        let again = trust_nss_with(None, Path::new("/nonexistent/ca.pem"), Path::new("/nonexistent"), &warned);
        assert_eq!(again, Ok(()), "told once: the next Sign in goes ahead");
    }
}
