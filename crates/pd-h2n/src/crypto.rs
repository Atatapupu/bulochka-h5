use aes::Aes128;
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use std::path::Path;
use thiserror::Error;

type Aes128CbcDec = cbc::Decryptor<Aes128>;

/// Static AES-128-CBC key for locked Hand2Note 3 config files (`.filter2l`, `.exstl`, `.profilel`, `.hprofilel`).
/// Documented in `H2N-DECODING-MANUAL.md` §1.1 and `h2n-decode.mjs`.
pub const H2N_AES_KEY: [u8; 16] = [
    0xFF, 0xFF, 0xEE, 0x04, 0xA2, 0xA6, 0x07, 0x08, 0x19, 0xA2, 0x11, 0x12, 0x65, 0x14, 0x15, 0x16,
];

/// Static AES-128-CBC IV for locked Hand2Note 3 config files (not prepended to file payload).
pub const H2N_AES_IV: [u8; 16] = [
    0xFF, 0xEE, 0xFF, 0x04, 0xA5, 0xA6, 0x07, 0xEE, 0x09, 0x11, 0x11, 0x12, 0x53, 0x14, 0x15, 0x16,
];

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("ciphertext is empty or not 16-byte AES block aligned (len={0})")]
    InvalidBlockLength(usize),
    #[error("AES-128-CBC PKCS7 unpad failed")]
    PaddingError,
    #[error("file is neither valid raw protobuf nor valid AES-128-CBC H2N3 protobuf")]
    UnrecognizedFormat,
}

/// Returns true if the file extension denotes a locked (AES-128-CBC encrypted) H2N3 file.
pub fn is_locked_extension(path: &Path) -> bool {
    let ext = match path.extension().and_then(|e| e.to_str()) {
        Some(e) => e.to_ascii_lowercase(),
        None => return false,
    };
    matches!(
        ext.as_str(),
        "profilel" | "hprofilel" | "filter2l" | "exstl" | "fgroup2l" | "tfontl" | "tbckdl"
            | "tborderl" | "aliasl" | "badgel"
    )
}

/// Decrypt an AES-128-CBC + PKCS7 encrypted H2N3 payload into raw protobuf bytes.
pub fn decrypt_h2n_bytes(cipher: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if cipher.is_empty() || !cipher.len().is_multiple_of(16) {
        return Err(CryptoError::InvalidBlockLength(cipher.len()));
    }
    let mut buf = cipher.to_vec();
    let dec = Aes128CbcDec::new(&H2N_AES_KEY.into(), &H2N_AES_IV.into());
    let plain = dec
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| CryptoError::PaddingError)?;
    let plain_len = plain.len();
    buf.truncate(plain_len);
    Ok(buf)
}

/// Outcome of smartly loading an H2N3 protobuf payload (raw or AES-decrypted).
#[derive(Debug, Clone)]
pub struct DecodedPayload {
    pub bytes: Vec<u8>,
    pub was_encrypted: bool,
}

/// Quick validation that `buf` parses completely as protobuf wire format to zero remaining bytes,
/// optionally requiring top-level field `107` (`MultiEntity` `[ProtoInclude]` wrapper).
pub fn is_valid_protobuf(buf: &[u8], require_f107: bool) -> bool {
    match crate::proto::parse_fields(buf) {
        Ok(fields) => {
            if fields.is_empty() {
                return !require_f107;
            }
            if require_f107 {
                fields.iter().any(|f| f.field_number == 107 && f.as_bytes().is_some())
            } else {
                true
            }
        }
        Err(_) => false,
    }
}

/// Smartly obtains plaintext protobuf bytes for any H2N3 Config file:
/// - Locked `*l` extensions (`.profilel`, `.hprofilel`, `.filter2l`, `.exstl`, etc.) are decrypted
///   with AES-128-CBC + PKCS7 first (with fallback to raw protobuf if a file was misnamed).
/// - Unencrypted extensions (`.profile`, `.hprofile`, `.filter2`, `.exst`, `.tfont`, `.tbckd`,
///   `.tborder`, `.fgroup2`, `.alias`, `.cg2`) are validated as raw protobuf first; if raw parsing
///   fails (or lacks `f107` when `expect_multi_entity` is true) and `len % 16 == 0`, falls back to
///   AES-128-CBC decryption.
pub fn resolve_h2n_payload(
    raw: &[u8],
    path: Option<&Path>,
    expect_multi_entity: bool,
) -> Result<DecodedPayload, CryptoError> {
    let locked_hint = path.map(is_locked_extension).unwrap_or(false);

    if locked_hint {
        if let Ok(plain) = decrypt_h2n_bytes(raw) {
            if is_valid_protobuf(&plain, expect_multi_entity) {
                return Ok(DecodedPayload {
                    bytes: plain,
                    was_encrypted: true,
                });
            }
        }
        // Fallback in case a locked extension actually holds raw protobuf.
        if is_valid_protobuf(raw, expect_multi_entity) {
            return Ok(DecodedPayload {
                bytes: raw.to_vec(),
                was_encrypted: false,
            });
        }
        return Err(CryptoError::UnrecognizedFormat);
    }

    // Unencrypted extension: try raw protobuf first.
    if is_valid_protobuf(raw, expect_multi_entity) {
        return Ok(DecodedPayload {
            bytes: raw.to_vec(),
            was_encrypted: false,
        });
    }

    // Fallback: some `.filter2` / `.exst` / `.profile` files are AES-encrypted despite missing `l`.
    if !raw.is_empty() && raw.len().is_multiple_of(16) {
        if let Ok(plain) = decrypt_h2n_bytes(raw) {
            if is_valid_protobuf(&plain, expect_multi_entity) {
                return Ok(DecodedPayload {
                    bytes: plain,
                    was_encrypted: true,
                });
            }
        }
    }

    // Last chance if expect_multi_entity was strict but file is empty/bare proto.
    if expect_multi_entity && is_valid_protobuf(raw, false) {
        return Ok(DecodedPayload {
            bytes: raw.to_vec(),
            was_encrypted: false,
        });
    }

    Err(CryptoError::UnrecognizedFormat)
}
