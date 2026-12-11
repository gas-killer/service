//! Loading the router's and nodes' private keys from key files.
//!
//! Both keys accept two formats:
//!
//! - **Plaintext**: `{"privateKey": "..."}`, as written by the eigenlayer setup image and
//!   `generate_key`. The BN254 key is a decimal scalar; the Schnorr key is `0x`-hex, bare 64-char
//!   hex, or a legacy decimal scalar (see [`schnorr::private_key_from_hex`]).
//! - **Encrypted**: the keystores `eigenlayer keys create` writes, a Web3 Secret Storage v3
//!   `crypto` object. `--key-type bls` keystores (which also carry `pubKey`) hold the BN254 key;
//!   `--key-type ecdsa` keystores hold the secp256k1 key the node signs with.
//!
//! An encrypted keystore's password comes from a password file when one is given, otherwise from
//! an environment variable ([`BLS_KEY_PASSWORD_ENV`], [`SCHNORR_KEY_PASSWORD_ENV`]).

use std::path::Path;

use alloy_signer_local::PrivateKeySigner;
use anyhow::{Context, Result, anyhow, bail, ensure};
use commonware_avs_core::bn254::Bn254;
use commonware_avs_core::bn254::keystore::load_private_key;

use crate::schnorr;

/// Environment variable holding the password for an encrypted BN254 (`--key-file`) keystore, used
/// when no password file is given.
pub const BLS_KEY_PASSWORD_ENV: &str = "BLS_KEY_PASSWORD";

/// Environment variable holding the password for an encrypted secp256k1 (`--schnorr-key-file`)
/// keystore, used when no password file is given.
pub const SCHNORR_KEY_PASSWORD_ENV: &str = "SCHNORR_KEY_PASSWORD";

/// The parts of a key file that decide how to load it.
struct KeyFile {
    json: serde_json::Value,
}

impl KeyFile {
    fn read(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("could not read key file {}", path.display()))?;
        let json = serde_json::from_str(&contents)
            .with_context(|| format!("could not parse key file {}", path.display()))?;
        Ok(Self { json })
    }

    /// Whether this is an encrypted keystore. geth writes `crypto`; some older tools write `Crypto`.
    fn is_encrypted(&self) -> bool {
        self.json.get("crypto").is_some() || self.json.get("Crypto").is_some()
    }

    /// Whether this is an EigenLayer BLS keystore, which carries the BN254 public key.
    fn is_bls_keystore(&self) -> bool {
        self.json.get("pubKey").is_some()
    }

    fn plaintext_private_key(&self) -> Result<&str> {
        self.json
            .get("privateKey")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                anyhow!("key file has neither `privateKey` nor an encrypted `crypto` section")
            })
    }
}

/// Loads the BN254 p2p identity key (`--key-file`) from a plaintext or encrypted key file.
///
/// The password for an encrypted keystore is read from `password_file` if given, else from
/// [`BLS_KEY_PASSWORD_ENV`].
pub fn load_bn254_signer(key_file: &str, password_file: Option<&str>) -> Result<Bn254> {
    let path = Path::new(key_file);
    let password = if KeyFile::read(path)?.is_encrypted() {
        Some(read_password(password_file, BLS_KEY_PASSWORD_ENV)?)
    } else {
        None
    };
    let key = load_private_key(path, password.as_deref())?;
    Bn254::new(key).map_err(|_| anyhow!("key file {key_file}: invalid BN254 private key"))
}

/// Loads the node's secp256k1 Schnorr signing key (`--schnorr-key-file`) from a plaintext or
/// encrypted key file.
///
/// The password for an encrypted keystore is read from `password_file` if given, else from
/// [`SCHNORR_KEY_PASSWORD_ENV`]. A BLS keystore is refused: its plaintext is a BN254 scalar, which
/// would otherwise decrypt into a valid but wrong secp256k1 key.
pub fn load_schnorr_key(
    key_file: &str,
    password_file: Option<&str>,
) -> Result<schnorr::PrivateKey> {
    let path = Path::new(key_file);
    let file = KeyFile::read(path)?;

    let key = if file.is_encrypted() {
        ensure!(
            !file.is_bls_keystore(),
            "key file {key_file} is a BLS keystore (it has `pubKey`); --schnorr-key-file needs the \
             operator's ECDSA keystore"
        );
        let password = read_password(password_file, SCHNORR_KEY_PASSWORD_ENV)?;
        let signer = PrivateKeySigner::decrypt_keystore(path, password)
            .map_err(|e| anyhow!("key file {key_file}: could not decrypt keystore: {e}"))?;
        signer.to_bytes().to_string()
    } else {
        file.plaintext_private_key()
            .with_context(|| format!("key file {key_file}"))?
            .to_string()
    };

    schnorr::private_key_from_hex(&key)
        .ok_or_else(|| anyhow!("key file {key_file}: not a valid secp256k1 private key"))
}

/// Reads a keystore password from `password_file` (one trailing newline stripped) or, without
/// one, from the environment variable `env`.
fn read_password(password_file: Option<&str>, env: &str) -> Result<String> {
    match password_file {
        Some(path) => {
            let contents = std::fs::read_to_string(path)
                .with_context(|| format!("could not read password file {path}"))?;
            Ok(contents
                .strip_suffix('\n')
                .map(|s| s.strip_suffix('\r').unwrap_or(s))
                .unwrap_or(&contents)
                .to_string())
        }
        None => match std::env::var(env) {
            Ok(password) => Ok(password),
            Err(std::env::VarError::NotPresent) => {
                bail!("key file is encrypted: pass a password file or set {env}")
            }
            Err(e) => Err(e).with_context(|| format!("reading {env}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use commonware_cryptography::Signer as _;
    use tempfile::TempDir;

    const PASSWORD: &str = "correct horse battery staple";

    /// A secp256k1 scalar that is also below the BN254 group order, so it can stand in for
    /// either key.
    const SCALAR_HEX: &str = "0x1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff001";

    fn write(dir: &TempDir, name: &str, contents: &str) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// Encrypts `SCALAR_HEX` into a v3 keystore at `<dir>/<name>`, adding `extra` top-level fields.
    fn write_keystore(dir: &TempDir, name: &str, extra: serde_json::Value) -> String {
        let scalar = alloy_primitives::hex::decode(SCALAR_HEX).unwrap();
        PrivateKeySigner::encrypt_keystore(
            dir.path(),
            &mut rand08::thread_rng(),
            &scalar,
            PASSWORD,
            Some(name),
        )
        .unwrap();
        let path = dir.path().join(name);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (k, v) in extra.as_object().unwrap() {
            json[k] = v.clone();
        }
        std::fs::write(&path, json.to_string()).unwrap();
        path.to_str().unwrap().to_string()
    }

    fn scalar_decimal() -> String {
        alloy_primitives::U256::from_str_radix(SCALAR_HEX.trim_start_matches("0x"), 16)
            .unwrap()
            .to_string()
    }

    #[test]
    fn schnorr_plaintext_and_keystore_load_the_same_key() {
        let dir = TempDir::new().unwrap();
        let plain = write(
            &dir,
            "plain.json",
            &format!(r#"{{"privateKey": "{SCALAR_HEX}"}}"#),
        );
        let keystore = write_keystore(&dir, "ecdsa.json", serde_json::json!({}));
        let password_file = write(&dir, "pw", &format!("{PASSWORD}\n"));

        let from_plain = load_schnorr_key(&plain, None).unwrap();
        let from_keystore = load_schnorr_key(&keystore, Some(&password_file)).unwrap();
        assert_eq!(from_plain.public_key(), from_keystore.public_key());
    }

    #[test]
    fn schnorr_keystore_with_wrong_password_is_rejected() {
        let dir = TempDir::new().unwrap();
        let keystore = write_keystore(&dir, "ecdsa.json", serde_json::json!({}));
        let password_file = write(&dir, "pw", "wrong");
        let err = load_schnorr_key(&keystore, Some(&password_file))
            .err()
            .expect("a wrong password must not decrypt");
        assert!(format!("{err:#}").contains("could not decrypt"), "{err:#}");
    }

    #[test]
    fn schnorr_refuses_a_bls_keystore() {
        let dir = TempDir::new().unwrap();
        let keystore = write_keystore(&dir, "bls.json", serde_json::json!({"pubKey": "E([1,2])"}));
        let password_file = write(&dir, "pw", PASSWORD);
        let err = load_schnorr_key(&keystore, Some(&password_file))
            .err()
            .expect("a BLS keystore must be refused");
        assert!(format!("{err:#}").contains("BLS keystore"), "{err:#}");
    }

    #[test]
    fn bn254_plaintext_and_keystore_load_the_same_key() {
        let dir = TempDir::new().unwrap();
        let plain = write(
            &dir,
            "plain.json",
            &format!(r#"{{"privateKey": "{}"}}"#, scalar_decimal()),
        );
        let keystore = write_keystore(&dir, "bls.json", serde_json::json!({"pubKey": "E([1,2])"}));
        let password_file = write(&dir, "pw", format!("{PASSWORD}\r\n").as_str());

        let from_plain = load_bn254_signer(&plain, None).unwrap();
        let from_keystore = load_bn254_signer(&keystore, Some(&password_file)).unwrap();
        assert_eq!(from_plain.public_key(), from_keystore.public_key());
    }

    #[test]
    fn bn254_plaintext_matches_the_previous_loader() {
        let dir = TempDir::new().unwrap();
        let decimal = scalar_decimal();
        let plain = write(
            &dir,
            "plain.json",
            &format!(r#"{{"privateKey": "{decimal}"}}"#),
        );
        let previous = commonware_avs_core::bn254::get_signer(&decimal);
        assert_eq!(
            load_bn254_signer(&plain, None).unwrap().public_key(),
            previous.public_key()
        );
    }

    #[test]
    fn encrypted_key_without_a_password_is_rejected() {
        let dir = TempDir::new().unwrap();
        let keystore = write_keystore(&dir, "ecdsa.json", serde_json::json!({}));
        // An env var name no test sets, so the result does not depend on the environment.
        let err = read_password(None, "GK_TEST_UNSET_KEY_PASSWORD").unwrap_err();
        assert!(
            format!("{err:#}").contains("pass a password file"),
            "{err:#}"
        );
        assert!(load_schnorr_key(&keystore, Some("/nonexistent/password")).is_err());
    }

    #[test]
    fn password_file_keeps_inner_whitespace() {
        let dir = TempDir::new().unwrap();
        let file = write(&dir, "pw", " spaced pass \n");
        assert_eq!(
            read_password(Some(&file), "UNUSED").unwrap(),
            " spaced pass "
        );
    }
}
