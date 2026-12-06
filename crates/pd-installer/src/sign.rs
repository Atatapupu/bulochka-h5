//! Offline Ed25519 release signing CLI (`pd-sign`) for Hand2Note 5.
//!
//! Keeps the release signing key strictly offline (USB drive / offline machine).
//! Signs the canonical update manifest (`latest.json`) produced from a GitHub Actions
//! `.msi` build and verifies signatures + SHA-256 hashes before publishing.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::Utc;
use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::Path;

const KEY_FILE_FORMAT: &str = "H2N5-SIGNING-SECRET-V1";
const SIGNED_ENVELOPE_FORMAT: &str = "h2n5-signed-update-v1";
const MANIFEST_DOMAIN_SEPARATOR: &[u8] = b"h2n5-update-manifest-v1\n";
const DEFAULT_REPO: &str = "Atatapupu/bulochka-h5";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PrivateSigningKeyFile {
    format: String,
    key_id: String,
    public_key_b64: String,
    secret_key_b64: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SignedUpdateEnvelope {
    format: String,
    key_id: String,
    signature_b64: String,
    payload: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct UpdateManifest {
    schema_version: u32,
    version: String,
    published_at: String,
    repo: String,
    tag: String,
    commit: String,
    release_url: String,
    notes_ru: String,
    notes_en: String,
    windows_x64_msi: MsiArtifactSpec,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MsiArtifactSpec {
    filename: String,
    url: String,
    size_bytes: u64,
    sha256: String,
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn derive_key_id(verifying_key: &VerifyingKey) -> String {
    let digest = Sha256::digest(verifying_key.as_bytes());
    hex_lower(&digest[..4])
}

fn build_signed_message(payload: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(MANIFEST_DOMAIN_SEPARATOR.len() + payload.len());
    msg.extend_from_slice(MANIFEST_DOMAIN_SEPARATOR);
    msg.extend_from_slice(payload.as_bytes());
    msg
}

fn hash_file_sha256(path: &Path) -> Result<(u64, String), String> {
    let f = File::open(path).map_err(|e| format!("open '{}': {e}", path.display()))?;
    let mut reader = BufReader::with_capacity(256 * 1024, f);
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("read '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hex_lower(&hasher.finalize())))
}

fn validate_semver(v: &str) -> Result<(), String> {
    let parts: Vec<&str> = v.trim().split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty() || p.parse::<u64>().is_err()) {
        return Err(format!("invalid version '{v}' (expected MAJOR.MINOR.PATCH)"));
    }
    Ok(())
}

fn cmd_keygen(out_path: &Path) -> Result<(), String> {
    if out_path.exists() {
        return Err(format!(
            "refusing to overwrite existing key file '{}' — move or pick a new path",
            out_path.display()
        ));
    }
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("create dir '{}': {e}", parent.display()))?;
    }

    let signing = SigningKey::generate(&mut rand_core::OsRng);
    let verifying = signing.verifying_key();
    let key_id = derive_key_id(&verifying);
    let pub_b64 = B64.encode(verifying.as_bytes());
    let sec_b64 = B64.encode(signing.to_bytes());

    let key_file = PrivateSigningKeyFile {
        format: KEY_FILE_FORMAT.to_string(),
        key_id: key_id.clone(),
        public_key_b64: pub_b64.clone(),
        secret_key_b64: sec_b64,
    };
    let json = serde_json::to_string_pretty(&key_file)
        .map_err(|e| format!("serialize key file: {e}"))?;
    fs::write(out_path, format!("{json}\n"))
        .map_err(|e| format!("write '{}': {e}", out_path.display()))?;

    println!("KEY_FILE={}", out_path.display());
    println!("KEY_ID={key_id}");
    println!("PUBLIC_KEY_B64={pub_b64}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_sign(
    key_path: &Path,
    msi_path: &Path,
    version: &str,
    commit: &str,
    repo: &str,
    download_url: Option<&str>,
    notes_ru: &str,
    notes_en: &str,
    out_path: &Path,
) -> Result<(), String> {
    validate_semver(version)?;
    let commit = commit.trim();
    if commit.is_empty() {
        return Err("--commit must not be empty".to_string());
    }
    let expected_bulochka = format!("Bulochka-h5-Setup-{version}.msi");
    let expected_legacy = format!("Hand2Note5-Setup-{version}.msi");
    let actual_filename = msi_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid MSI path '{}'", msi_path.display()))?;
    if actual_filename != expected_bulochka && actual_filename != expected_legacy {
        return Err(format!(
            "MSI filename '{actual_filename}' does not match expected '{expected_bulochka}' or '{expected_legacy}'"
        ));
    }

    let key_raw = fs::read_to_string(key_path)
        .map_err(|e| format!("read key '{}': {e}", key_path.display()))?;
    let key_file: PrivateSigningKeyFile = serde_json::from_str(&key_raw)
        .map_err(|e| format!("parse key '{}': {e}", key_path.display()))?;
    if key_file.format != KEY_FILE_FORMAT {
        return Err(format!("unsupported key file format '{}'", key_file.format));
    }

    let sec_bytes = B64
        .decode(key_file.secret_key_b64.trim())
        .map_err(|e| format!("decode secret_key_b64: {e}"))?;
    let sec_arr: [u8; 32] = sec_bytes
        .try_into()
        .map_err(|_| "secret_key_b64 must decode to 32 bytes".to_string())?;
    let signing = SigningKey::from_bytes(&sec_arr);
    let verifying = signing.verifying_key();
    let derived_id = derive_key_id(&verifying);
    let derived_pub_b64 = B64.encode(verifying.as_bytes());
    if derived_pub_b64 != key_file.public_key_b64.trim() || derived_id != key_file.key_id {
        return Err("key file internal public/key_id consistency check failed".to_string());
    }

    let (size_bytes, sha256) = hash_file_sha256(msi_path)?;
    let tag = format!("v{version}");
    let url = download_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("https://github.com/{repo}/releases/download/{tag}/{actual_filename}"));

    let manifest = UpdateManifest {
        schema_version: 1,
        version: version.to_string(),
        published_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        repo: repo.to_string(),
        tag: tag.clone(),
        commit: commit.to_string(),
        release_url: format!("https://github.com/{repo}/releases/tag/{tag}"),
        notes_ru: notes_ru.to_string(),
        notes_en: notes_en.to_string(),
        windows_x64_msi: MsiArtifactSpec {
            filename: actual_filename.to_string(),
            url,
            size_bytes,
            sha256: sha256.clone(),
        },
    };
    let payload = serde_json::to_string(&manifest)
        .map_err(|e| format!("serialize manifest payload: {e}"))?;
    let signature = signing.sign(&build_signed_message(&payload));

    let envelope = SignedUpdateEnvelope {
        format: SIGNED_ENVELOPE_FORMAT.to_string(),
        key_id: derived_id.clone(),
        signature_b64: B64.encode(signature.to_bytes()),
        payload,
    };
    let envelope_json = serde_json::to_string_pretty(&envelope)
        .map_err(|e| format!("serialize envelope: {e}"))?;
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("create dir '{}': {e}", parent.display()))?;
    }
    fs::write(out_path, format!("{envelope_json}\n"))
        .map_err(|e| format!("write '{}': {e}", out_path.display()))?;

    // Self-verify written manifest & MSI immediately before exiting.
    verify_manifest_file(&derived_pub_b64, out_path, Some(msi_path))?;
    println!("SIGNED_MANIFEST={}", out_path.display());
    println!("KEY_ID={derived_id}");
    println!("VERSION={version}");
    println!("MSI_SIZE_BYTES={size_bytes}");
    println!("MSI_SHA256={sha256}");
    Ok(())
}

fn verify_manifest_file(
    pubkey_b64: &str,
    manifest_path: &Path,
    msi_path: Option<&Path>,
) -> Result<UpdateManifest, String> {
    let pub_bytes = B64
        .decode(pubkey_b64.trim())
        .map_err(|e| format!("decode pubkey: {e}"))?;
    let pub_arr: [u8; 32] = pub_bytes
        .try_into()
        .map_err(|_| "pubkey must decode to 32 bytes".to_string())?;
    let verifying = VerifyingKey::from_bytes(&pub_arr)
        .map_err(|e| format!("invalid Ed25519 public key: {e}"))?;
    let expected_key_id = derive_key_id(&verifying);

    let raw = fs::read_to_string(manifest_path)
        .map_err(|e| format!("read manifest '{}': {e}", manifest_path.display()))?;
    let envelope: SignedUpdateEnvelope = serde_json::from_str(&raw)
        .map_err(|e| format!("parse signed envelope '{}': {e}", manifest_path.display()))?;
    if envelope.format != SIGNED_ENVELOPE_FORMAT {
        return Err(format!("unexpected envelope format '{}'", envelope.format));
    }
    if envelope.key_id != expected_key_id {
        return Err(format!(
            "key_id mismatch: envelope='{}' != pubkey='{expected_key_id}'",
            envelope.key_id
        ));
    }

    let sig_bytes = B64
        .decode(envelope.signature_b64.trim())
        .map_err(|e| format!("decode signature_b64: {e}"))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "signature_b64 must decode to 64 bytes".to_string())?;
    let signature = Signature::from_bytes(&sig_arr);
    verifying
        .verify(&build_signed_message(&envelope.payload), &signature)
        .map_err(|_| "Ed25519 signature verification failed".to_string())?;

    let manifest: UpdateManifest = serde_json::from_str(&envelope.payload)
        .map_err(|e| format!("parse signed payload: {e}"))?;
    if manifest.schema_version != 1 {
        return Err(format!("unsupported schema_version {}", manifest.schema_version));
    }
    validate_semver(&manifest.version)?;

    if let Some(msi) = msi_path {
        let (actual_size, actual_sha) = hash_file_sha256(msi)?;
        if actual_size != manifest.windows_x64_msi.size_bytes {
            return Err(format!(
                "MSI size mismatch: actual={actual_size} != signed={}",
                manifest.windows_x64_msi.size_bytes
            ));
        }
        if actual_sha != manifest.windows_x64_msi.sha256 {
            return Err(format!(
                "MSI SHA-256 mismatch: actual={actual_sha} != signed={}",
                manifest.windows_x64_msi.sha256
            ));
        }
    }

    Ok(manifest)
}

fn parse_flags(args: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let k = &args[i];
        if let Some((flag, val)) = k.split_once('=') {
            out.insert(flag.to_string(), val.to_string());
            i += 1;
            continue;
        }
        if !k.starts_with("--") {
            return Err(format!("unexpected argument '{k}'"));
        }
        if i + 1 >= args.len() {
            return Err(format!("flag '{k}' requires a value"));
        }
        out.insert(k.clone(), args[i + 1].clone());
        i += 2;
    }
    Ok(out)
}

fn print_usage() {
    eprintln!(
        "Usage:
  pd-sign keygen --out <key_path>
  pd-sign sign --key <key_path> --msi <msi_path> --version <X.Y.Z> --commit <git_sha> [--repo Atatapupu/bulochka-h5] [--download-url <url>] [--notes-ru <text>] [--notes-en <text>] --out <latest.json>
  pd-sign verify --pubkey <b64> --manifest <latest.json> [--msi <msi_path>]"
    );
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(sub) = args.get(1).map(String::as_str) else {
        print_usage();
        return Err("missing subcommand".to_string());
    };
    let flags = parse_flags(&args[2..])?;
    let need = |k: &str| -> Result<&str, String> {
        flags
            .get(k)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("missing required flag {k}"))
    };

    match sub {
        "keygen" => cmd_keygen(Path::new(need("--out")?)),
        "sign" => cmd_sign(
            Path::new(need("--key")?),
            Path::new(need("--msi")?),
            need("--version")?,
            need("--commit")?,
            flags.get("--repo").map(String::as_str).unwrap_or(DEFAULT_REPO),
            flags.get("--download-url").map(String::as_str),
            flags.get("--notes-ru").map(String::as_str).unwrap_or(""),
            flags.get("--notes-en").map(String::as_str).unwrap_or(""),
            Path::new(need("--out")?),
        ),
        "verify" => {
            let m = verify_manifest_file(
                need("--pubkey")?,
                Path::new(need("--manifest")?),
                flags.get("--msi").map(Path::new),
            )?;
            println!(
                "VERIFY_OK version={} sha256={}",
                m.version, m.windows_x64_msi.sha256
            );
            Ok(())
        }
        other => {
            print_usage();
            Err(format!("unknown subcommand '{other}'"))
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Err(err) = run(&args) {
        eprintln!("PD_SIGN_ERROR: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempTestDir(std::path::PathBuf);
    impl TempTestDir {
        fn new(name: &str) -> Self {
            let p = env::temp_dir().join(format!("pd_sign_test_{}_{}", name, std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn keygen_sign_verify_and_rejects_tampering() {
        let dir = TempTestDir::new("roundtrip");
        let key_path = dir.0.join("release.key");
        let msi_path = dir.0.join("Hand2Note5-Setup-5.0.32.msi");
        let manifest_path = dir.0.join("latest.json");

        fs::write(&msi_path, vec![0x5Au8; 4096]).unwrap();
        cmd_keygen(&key_path).unwrap();
        // Must refuse to overwrite existing key
        assert!(cmd_keygen(&key_path).is_err());

        let kf: PrivateSigningKeyFile =
            serde_json::from_str(&fs::read_to_string(&key_path).unwrap()).unwrap();

        cmd_sign(
            &key_path,
            &msi_path,
            "5.0.32",
            "deadbeef1234",
            DEFAULT_REPO,
            None,
            "Фикс скорости",
            "Speed fix",
            &manifest_path,
        )
        .unwrap();

        let verified = verify_manifest_file(&kf.public_key_b64, &manifest_path, Some(&msi_path)).unwrap();
        assert_eq!(verified.version, "5.0.32");

        // Wrong public key rejects
        let wrong_pub = B64.encode([7u8; 32]);
        assert!(verify_manifest_file(&wrong_pub, &manifest_path, Some(&msi_path)).is_err());

        // 1-byte tampered payload rejects
        let mut env: SignedUpdateEnvelope =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        env.payload = env.payload.replace("5.0.32", "5.0.33");
        let tampered_manifest = dir.0.join("tampered.json");
        fs::write(&tampered_manifest, serde_json::to_string(&env).unwrap()).unwrap();
        assert!(verify_manifest_file(&kf.public_key_b64, &tampered_manifest, None).is_err());

        // Also accept Bulochka-h5-Setup-{version}.msi cleanly while still rejecting arbitrary filenames
        let bulochka_msi = dir.0.join("Bulochka-h5-Setup-5.0.64.msi");
        let bulochka_manifest = dir.0.join("bulochka_latest.json");
        fs::write(&bulochka_msi, vec![0x42u8; 4096]).unwrap();
        cmd_sign(
            &key_path,
            &bulochka_msi,
            "5.0.64",
            "cafebabe1234",
            DEFAULT_REPO,
            None,
            "Ребрендинг",
            "Rebrand",
            &bulochka_manifest,
        )
        .unwrap();
        let verified_bulochka =
            verify_manifest_file(&kf.public_key_b64, &bulochka_manifest, Some(&bulochka_msi)).unwrap();
        assert_eq!(verified_bulochka.version, "5.0.64");

        let bad_msi = dir.0.join("OtherApp-Setup-5.0.64.msi");
        fs::write(&bad_msi, vec![0x42u8; 4096]).unwrap();
        assert!(cmd_sign(
            &key_path,
            &bad_msi,
            "5.0.64",
            "cafebabe1234",
            DEFAULT_REPO,
            None,
            "Bad",
            "Bad",
            &dir.0.join("bad_latest.json"),
        )
        .is_err());

        // 1-byte tampered MSI rejects
        let mut bytes = fs::read(&msi_path).unwrap();
        bytes[100] ^= 0x01;
        fs::write(&msi_path, bytes).unwrap();
        assert!(verify_manifest_file(&kf.public_key_b64, &manifest_path, Some(&msi_path)).is_err());
    }
}
