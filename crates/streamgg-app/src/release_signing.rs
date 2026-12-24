//! Signs an update package the way installed StreamGG apps verify it (`services::updater::verify`,
//! `requireSignedVersion`): a prehashed minisign signature whose
//! trusted comment is `timestamp:<unix seconds>\tfile:<file name>\tversion:<version>`, written as
//! the `.sig` file's content, base64 of the signature file. The key is base64 of a minisign
//! secret key file, with its password. Only the `sign-update` release tool and the tests build this.

use std::io::Cursor;

use base64::Engine as _;

#[derive(Debug, thiserror::Error)]
pub enum SignError {
    #[error("the key is not base64 text: {0}")]
    KeyEncoding(String),
    #[error("minisign: {0}")]
    Minisign(#[from] minisign::PError),
}

/// The `.sig` content for `data`, the package named `file`, made for `version`.
pub fn sign(
    data: &[u8],
    file: &str,
    version: &str,
    key: &str,
    password: &str,
    timestamp: u64,
) -> Result<String, SignError> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(key.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| SignError::KeyEncoding("not the contents of a .key file".into()))?;
    let secret =
        minisign::SecretKeyBox::from_string(&key)?.into_secret_key(Some(password.into()))?;
    let trusted = format!("timestamp:{timestamp}\tfile:{file}\tversion:{version}");
    let signature = minisign::sign(
        None,
        &secret,
        Cursor::new(data),
        Some(&trusted),
        Some("signature from streamgg secret key"),
    )?;
    Ok(base64::engine::general_purpose::STANDARD.encode(signature.into_string()))
}
