//! In-memory decryption for password-protected OOXML (`.xlsx`) files using MS-OFFCRYPTO.
//!
//! Supports:
//! - Compound File Binary (CFB / OLE2) container parsing (v3 512-byte and v4 4096-byte sectors,
//!   including MiniFAT and DIFAT chains).
//! - MS-OFFCRYPTO **Agile Encryption** (`4.4`): AES-128/192/256 CBC with SHA-1/256/384/512.
//! - MS-OFFCRYPTO **Standard Encryption** (`2.2`, `3.2`, `4.2`): AES-128/192/256 ECB with SHA-1.
//!
//! Decrypted bytes stay in memory wrapped in [`Zeroizing`] and are never written to disk.
//! Passwords are never accepted as CLI arguments or included in errors/logs.

use aes::cipher::{BlockCipherDecrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::io::IsTerminal;
use stockwise_venues::secrets::SecretBackend;
use zeroize::Zeroizing;

/// OLE2 / CFB magic signature.
pub(super) const CFB_SIGNATURE: [u8; 8] = [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1];

const ENDOFCHAIN: u32 = 0xffff_fffe;
const FREESECT: u32 = 0xffff_ffff;
const NOSTREAM: u32 = 0xffff_ffff;
const MAX_REGULAR_SECTOR: u32 = 0xffff_fffa;

/// Keyring account prefix for holdings file passwords.
pub(super) const KEYRING_PREFIX: &str = "holdings-password:";

/// Maximum allowed spin count to guard against crafted denial-of-service files.
const MAX_SPIN_COUNT: u32 = 10_000_000;

/// Maximum accepted password byte length on `--password-stdin`.
const MAX_PASSWORD_BYTES: usize = 1024;

/// Maximum decrypted package size (must not exceed the file/unpack budget).
const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;

// MS-OFFCRYPTO 2.3.4.11 & 2.3.4.12 block keys for Agile Encryption.
const BLOCK_KEY_VERIFIER_HASH_INPUT: [u8; 8] = [0xfe, 0xa7, 0xd2, 0x76, 0x3b, 0x4b, 0x9e, 0x79];
const BLOCK_KEY_VERIFIER_HASH_VALUE: [u8; 8] = [0xd7, 0xaa, 0x0f, 0x6d, 0x30, 0x61, 0x34, 0x4e];
const BLOCK_KEY_ENCRYPTED_KEY: [u8; 8] = [0x14, 0x6e, 0x0b, 0xe7, 0xab, 0xac, 0xd0, 0xd6];

/// Errors returned while inspecting or decrypting an encrypted `.xlsx` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DecryptError {
    /// The CFB file does not contain `EncryptionInfo` and `EncryptedPackage` streams (e.g. legacy `.xls`).
    NotEncrypted,
    /// The supplied password did not verify against the file's encryption header.
    WrongPassword,
    /// The encryption scheme or algorithm is not supported.
    Unsupported(String),
    /// The container or encryption metadata is malformed or truncated.
    Corrupt(String),
}

impl std::fmt::Display for DecryptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotEncrypted => f.write_str("it is an old .xls file, not an encrypted .xlsx"),
            Self::WrongPassword => f.write_str("wrong password"),
            Self::Unsupported(msg) => write!(f, "unsupported encryption: {msg}"),
            Self::Corrupt(msg) => write!(f, "the encrypted file is damaged ({msg})"),
        }
    }
}

/// Returns `true` when `bytes` begins with the OLE2/CFB signature.
pub(super) fn is_cfb(bytes: &[u8]) -> bool {
    bytes.starts_with(&CFB_SIGNATURE)
}

/// Classification of a CFB (OLE2) file header and directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CfbKind {
    /// Contains both `EncryptionInfo` and `EncryptedPackage` streams (encrypted `.xlsx`).
    Encrypted,
    /// Valid CFB container without OOXML encryption streams (e.g. legacy `.xls`).
    LegacyOrOther,
    /// Starts with the CFB signature, but the container is malformed or truncated.
    Corrupt(String),
}

/// Inspect a CFB container to distinguish encrypted `.xlsx`, legacy `.xls`, and corrupt files.
pub(super) fn inspect_cfb(bytes: &[u8]) -> CfbKind {
    match Cfb::parse(bytes) {
        Ok(cfb) if cfb.has_stream("EncryptionInfo") && cfb.has_stream("EncryptedPackage") => {
            CfbKind::Encrypted
        }
        Ok(_) => CfbKind::LegacyOrOther,
        Err(err) => CfbKind::Corrupt(err.to_string()),
    }
}

/// Returns `true` when `bytes` is a CFB file containing both `EncryptionInfo` and
/// `EncryptedPackage` directory entries.
#[cfg(test)]
pub(super) fn is_encrypted_ooxml(bytes: &[u8]) -> bool {
    is_cfb(bytes) && matches!(inspect_cfb(bytes), CfbKind::Encrypted)
}

/// Keyring account name for a password profile.
pub(super) fn keyring_account(profile: &str) -> String {
    format!("{KEYRING_PREFIX}{profile}")
}

/// Resolve the password for an encrypted file using the configured safe source.
///
/// Order:
/// 1. `--password-stdin`: read one line from stdin (stripping trailing `\r`/`\n`).
/// 2. `--password-keyring <profile>`: look up `holdings-password:<profile>` in `backend`.
/// 3. Interactive terminal: hidden prompt via `rpassword::prompt_password`.
/// 4. Non-interactive without flags: error telling the user which flags to pass.
pub(super) fn resolve_password(
    password_stdin: bool,
    password_keyring: Option<&str>,
    shown_file: &str,
    backend: &dyn SecretBackend,
) -> Result<Zeroizing<String>, String> {
    if password_stdin {
        return read_password_from(std::io::stdin().lock());
    }
    if let Some(profile) = password_keyring {
        return resolve_keyring_password(profile, backend);
    }
    if std::io::stdin().is_terminal() {
        let prompt = format!("Password for `{shown_file}`: ");
        let entered = rpassword::prompt_password(prompt)
            .map_err(|_| "cannot read password from terminal".to_string())?;
        let entered = Zeroizing::new(entered);
        if entered.is_empty() {
            return Err("empty password supplied".to_string());
        }
        return Ok(entered);
    }
    Err(
        "it is password-protected; run interactively for a hidden prompt, or pass \
         `--password-stdin` or `--password-keyring <profile>`"
            .to_string(),
    )
}

fn read_password_from<R: std::io::Read>(reader: R) -> Result<Zeroizing<String>, String> {
    use std::io::BufRead;
    let mut line = Zeroizing::new(String::new());
    let mut limited = std::io::BufReader::new(reader.take((MAX_PASSWORD_BYTES + 2) as u64));
    limited
        .read_line(&mut line)
        .map_err(|_| "cannot read password from stdin".to_string())?;
    let trimmed = trim_line_password(line)?;
    if trimmed.len() > MAX_PASSWORD_BYTES {
        return Err(format!(
            "password on stdin exceeds {MAX_PASSWORD_BYTES} bytes"
        ));
    }
    Ok(trimmed)
}

fn trim_line_password(mut line: Zeroizing<String>) -> Result<Zeroizing<String>, String> {
    while line.ends_with(['\n', '\r']) {
        line.pop();
    }
    if line.is_empty() {
        return Err("empty password supplied on stdin".to_string());
    }
    Ok(line)
}

fn resolve_keyring_password(
    profile: &str,
    backend: &dyn SecretBackend,
) -> Result<Zeroizing<String>, String> {
    let profile = profile.trim();
    if profile.is_empty() {
        return Err("`--password-keyring` profile name cannot be empty".to_string());
    }
    let account = keyring_account(profile);
    let found = backend.get(&account).map_err(|_| {
        format!(
            "cannot read password profile `{profile}` from {}",
            backend.name()
        )
    })?;
    match found {
        Some(value) if !value.is_empty() => Ok(Zeroizing::new(value)),
        _ => Err(format!(
            "no password found in {} for profile `{profile}` (account `{account}`)",
            backend.name()
        )),
    }
}

/// Decrypt an encrypted OOXML (`.xlsx`) CFB container directly in memory.
pub(super) fn decrypt_ooxml(
    bytes: &[u8],
    password: &str,
) -> Result<Zeroizing<Vec<u8>>, DecryptError> {
    let cfb = Cfb::parse(bytes)?;
    let info = cfb
        .read_stream("EncryptionInfo")?
        .ok_or(DecryptError::NotEncrypted)?;
    let pkg = cfb
        .read_stream("EncryptedPackage")?
        .ok_or(DecryptError::NotEncrypted)?;

    if info.len() < 8 {
        return Err(DecryptError::Corrupt("EncryptionInfo too short".into()));
    }
    let version_major = u16_le(&info, 0)?;
    let version_minor = u16_le(&info, 2)?;
    let _flags = u32_le(&info, 4)?;

    let password_utf16 = encode_utf16le(password);
    let decrypted = match (version_major, version_minor) {
        (4, 4) => decrypt_agile(&info[8..], &pkg, &password_utf16)?,
        (2..=4, 2) => decrypt_standard(&info[8..], &pkg, &password_utf16)?,
        _ => {
            return Err(DecryptError::Unsupported(format!(
                "MS-OFFCRYPTO version {version_major}.{version_minor}"
            )));
        }
    };
    Ok(decrypted)
}

fn encode_utf16le(s: &str) -> Zeroizing<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    Zeroizing::new(out)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Hash algorithms
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashAlg {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlg {
    fn from_name(name: &str) -> Result<Self, DecryptError> {
        match name.to_ascii_uppercase().as_str() {
            "SHA1" | "SHA-1" => Ok(Self::Sha1),
            "SHA256" | "SHA-256" => Ok(Self::Sha256),
            "SHA384" | "SHA-384" => Ok(Self::Sha384),
            "SHA512" | "SHA-512" => Ok(Self::Sha512),
            other => Err(DecryptError::Unsupported(format!("hash algorithm {other}"))),
        }
    }

    fn digest(self, parts: &[&[u8]]) -> Zeroizing<Vec<u8>> {
        match self {
            Self::Sha1 => {
                let mut h = Sha1::new();
                for p in parts {
                    h.update(p);
                }
                Zeroizing::new(h.finalize().to_vec())
            }
            Self::Sha256 => {
                let mut h = Sha256::new();
                for p in parts {
                    h.update(p);
                }
                Zeroizing::new(h.finalize().to_vec())
            }
            Self::Sha384 => {
                let mut h = Sha384::new();
                for p in parts {
                    h.update(p);
                }
                Zeroizing::new(h.finalize().to_vec())
            }
            Self::Sha512 => {
                let mut h = Sha512::new();
                for p in parts {
                    h.update(p);
                }
                Zeroizing::new(h.finalize().to_vec())
            }
        }
    }

    const fn output_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
}

/// Resize digest buffer to `target_len`, padding with `0x36` per MS-OFFCRYPTO 2.3.4.11.
fn fit_block(mut buf: Zeroizing<Vec<u8>>, target_len: usize) -> Zeroizing<Vec<u8>> {
    if buf.len() > target_len {
        buf.truncate(target_len);
    } else if buf.len() < target_len {
        buf.resize(target_len, 0x36);
    }
    buf
}

// ---------------------------------------------------------------------------
// AES-CBC and AES-ECB helpers (no padding removal)
// ---------------------------------------------------------------------------

enum AesDecryptor {
    Aes128(Box<Aes128>),
    Aes192(Box<Aes192>),
    Aes256(Box<Aes256>),
}

impl AesDecryptor {
    fn new(key: &[u8]) -> Result<Self, DecryptError> {
        match key.len() {
            16 => Aes128::new_from_slice(key)
                .map(|c| Self::Aes128(Box::new(c)))
                .map_err(|_| DecryptError::Corrupt("invalid AES-128 key".into())),
            24 => Aes192::new_from_slice(key)
                .map(|c| Self::Aes192(Box::new(c)))
                .map_err(|_| DecryptError::Corrupt("invalid AES-192 key".into())),
            32 => Aes256::new_from_slice(key)
                .map(|c| Self::Aes256(Box::new(c)))
                .map_err(|_| DecryptError::Corrupt("invalid AES-256 key".into())),
            n => Err(DecryptError::Unsupported(format!(
                "AES key length {n} bytes"
            ))),
        }
    }

    fn decrypt_block(&self, block: &mut [u8; 16]) {
        let arr = block.into();
        match self {
            Self::Aes128(c) => c.decrypt_block(arr),
            Self::Aes192(c) => c.decrypt_block(arr),
            Self::Aes256(c) => c.decrypt_block(arr),
        }
    }
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Zeroizing<Vec<u8>>, DecryptError> {
    let cipher = AesDecryptor::new(key)?;
    aes_cbc_decrypt_with(&cipher, iv, data)
}

fn aes_cbc_decrypt_with(
    cipher: &AesDecryptor,
    iv: &[u8],
    data: &[u8],
) -> Result<Zeroizing<Vec<u8>>, DecryptError> {
    if iv.len() != 16 {
        return Err(DecryptError::Corrupt(format!(
            "AES-CBC IV must be 16 bytes, got {}",
            iv.len()
        )));
    }
    if !data.len().is_multiple_of(16) {
        return Err(DecryptError::Corrupt(
            "AES-CBC ciphertext is not block-aligned".into(),
        ));
    }
    let mut out = Zeroizing::new(Vec::with_capacity(data.len()));
    let mut prev: [u8; 16] = iv
        .try_into()
        .map_err(|_| DecryptError::Corrupt("invalid IV".into()))?;
    for &ct in data.as_chunks::<16>().0 {
        let mut block = ct;
        cipher.decrypt_block(&mut block);
        for (b, &p) in block.iter_mut().zip(prev.iter()) {
            *b ^= p;
        }
        out.extend_from_slice(&block);
        prev = ct;
    }
    Ok(out)
}

fn aes_ecb_decrypt(key: &[u8], data: &[u8]) -> Result<Zeroizing<Vec<u8>>, DecryptError> {
    if !data.len().is_multiple_of(16) {
        return Err(DecryptError::Corrupt(
            "AES-ECB ciphertext is not block-aligned".into(),
        ));
    }
    let cipher = AesDecryptor::new(key)?;
    let mut out = Zeroizing::new(Vec::with_capacity(data.len()));
    for &block in data.as_chunks::<16>().0 {
        let mut block = block;
        cipher.decrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// MS-OFFCRYPTO Agile Encryption (4.4)
// ---------------------------------------------------------------------------

struct AgileKeyData {
    block_size: usize,
    key_bytes: usize,
    hash_alg: HashAlg,
    salt: Vec<u8>,
}

struct AgileKeyEncryptor {
    spin_count: u32,
    block_size: usize,
    key_bytes: usize,
    salt_size: usize,
    hash_size: usize,
    hash_alg: HashAlg,
    salt: Vec<u8>,
    encrypted_verifier_hash_input: Vec<u8>,
    encrypted_verifier_hash_value: Vec<u8>,
    encrypted_key_value: Vec<u8>,
}

fn decrypt_agile(
    xml_bytes: &[u8],
    encrypted_package: &[u8],
    password_utf16: &[u8],
) -> Result<Zeroizing<Vec<u8>>, DecryptError> {
    let xml = std::str::from_utf8(xml_bytes)
        .map_err(|_| DecryptError::Corrupt("EncryptionInfo XML is not UTF-8".into()))?;

    let key_data = parse_agile_key_data(xml)?;
    let key_enc = parse_agile_key_encryptor(xml)?;

    if key_enc.spin_count > MAX_SPIN_COUNT {
        return Err(DecryptError::Unsupported(format!(
            "spinCount {} exceeds safety limit",
            key_enc.spin_count
        )));
    }
    if key_enc.block_size != 16 || key_data.block_size != 16 {
        return Err(DecryptError::Unsupported(
            "only 16-byte AES block size is supported".into(),
        ));
    }

    // MS-OFFCRYPTO 2.3.4.11: iterated password hash.
    let mut h = key_enc.hash_alg.digest(&[&key_enc.salt, password_utf16]);
    for i in 0..key_enc.spin_count {
        let iter = i.to_le_bytes();
        h = key_enc.hash_alg.digest(&[&iter, &h]);
    }

    let derive = |block_key: &[u8]| -> Zeroizing<Vec<u8>> {
        let raw = key_enc.hash_alg.digest(&[&h, block_key]);
        fit_block(raw, key_enc.key_bytes)
    };

    let iv = key_enc
        .salt
        .get(..key_enc.block_size)
        .ok_or_else(|| DecryptError::Corrupt("keyEncryptor salt shorter than blockSize".into()))?;

    let verifier_input_key = derive(&BLOCK_KEY_VERIFIER_HASH_INPUT);
    let verifier_input = aes_cbc_decrypt(
        &verifier_input_key,
        iv,
        &key_enc.encrypted_verifier_hash_input,
    )?;

    let verifier_value_key = derive(&BLOCK_KEY_VERIFIER_HASH_VALUE);
    let verifier_value = aes_cbc_decrypt(
        &verifier_value_key,
        iv,
        &key_enc.encrypted_verifier_hash_value,
    )?;

    let verifier_input_data = verifier_input.get(..key_enc.salt_size).ok_or_else(|| {
        DecryptError::Corrupt("decrypted verifier input shorter than saltSize".into())
    })?;
    let expected_hash = key_enc.hash_alg.digest(&[verifier_input_data]);
    if key_enc.hash_size != expected_hash.len() {
        return Err(DecryptError::Corrupt(
            "encryptedKey hashSize does not match hash output length".into(),
        ));
    }
    let Some(actual_hash) = verifier_value.get(..key_enc.hash_size) else {
        return Err(DecryptError::Corrupt(
            "decrypted verifier hash shorter than hashSize".into(),
        ));
    };
    if !ct_eq(&expected_hash, actual_hash) {
        return Err(DecryptError::WrongPassword);
    }

    let pkg_key_enc_key = derive(&BLOCK_KEY_ENCRYPTED_KEY);
    let mut pkg_key = aes_cbc_decrypt(&pkg_key_enc_key, iv, &key_enc.encrypted_key_value)?;
    if pkg_key.len() < key_data.key_bytes {
        return Err(DecryptError::Corrupt(
            "decrypted package key shorter than keyBits".into(),
        ));
    }
    pkg_key.truncate(key_data.key_bytes);

    decrypt_agile_package(&pkg_key, &key_data, encrypted_package)
}

fn decrypt_agile_package(
    pkg_key: &[u8],
    key_data: &AgileKeyData,
    encrypted_package: &[u8],
) -> Result<Zeroizing<Vec<u8>>, DecryptError> {
    if encrypted_package.len() < 8 {
        return Err(DecryptError::Corrupt("EncryptedPackage too short".into()));
    }
    let total_size_u64 = u64_le(encrypted_package, 0)?;
    let total_size = usize::try_from(total_size_u64)
        .ok()
        .filter(|&n| n <= MAX_PACKAGE_BYTES)
        .ok_or_else(|| DecryptError::Corrupt("EncryptedPackage size out of range".into()))?;

    let ciphertext = &encrypted_package[8..];
    if ciphertext.len() < total_size {
        return Err(DecryptError::Corrupt(
            "EncryptedPackage shorter than declared size".into(),
        ));
    }

    let cipher = AesDecryptor::new(pkg_key)?;
    let mut out = Zeroizing::new(Vec::with_capacity(ciphertext.len()));
    for (seg_idx, segment) in ciphertext.chunks(4096).enumerate() {
        let seg_u32 = u32::try_from(seg_idx)
            .map_err(|_| DecryptError::Corrupt("segment index overflow".into()))?;
        let iv_raw = key_data
            .hash_alg
            .digest(&[&key_data.salt, &seg_u32.to_le_bytes()]);
        let iv = fit_block(iv_raw, key_data.block_size);
        let plain = aes_cbc_decrypt_with(&cipher, &iv, segment)?;
        out.extend_from_slice(&plain);
        if out.len() >= total_size {
            break;
        }
    }
    out.truncate(total_size);
    Ok(out)
}

fn parse_agile_key_data(xml: &str) -> Result<AgileKeyData, DecryptError> {
    let tag = find_xml_tag(xml, "keyData")
        .ok_or_else(|| DecryptError::Corrupt("missing <keyData>".into()))?;
    let cipher = xml_attr(tag, "cipherAlgorithm")
        .ok_or_else(|| DecryptError::Corrupt("missing keyData cipherAlgorithm".into()))?;
    if !cipher.eq_ignore_ascii_case("AES") {
        return Err(DecryptError::Unsupported(format!(
            "keyData cipher {cipher}"
        )));
    }
    let chaining = xml_attr(tag, "cipherChaining").unwrap_or("ChainingModeCBC");
    if !chaining.eq_ignore_ascii_case("ChainingModeCBC") {
        return Err(DecryptError::Unsupported(format!(
            "keyData chaining {chaining}"
        )));
    }
    let block_size = parse_usize_attr(tag, "blockSize")?;
    let key_bits = parse_usize_attr(tag, "keyBits")?;
    if !key_bits.is_multiple_of(8) {
        return Err(DecryptError::Corrupt(
            "keyData keyBits not byte-aligned".into(),
        ));
    }
    let hash_name = xml_attr(tag, "hashAlgorithm")
        .ok_or_else(|| DecryptError::Corrupt("missing keyData hashAlgorithm".into()))?;
    let hash_alg = HashAlg::from_name(hash_name)?;
    let salt = parse_b64_attr(tag, "saltValue")?;
    Ok(AgileKeyData {
        block_size,
        key_bytes: key_bits / 8,
        hash_alg,
        salt,
    })
}

fn parse_agile_key_encryptor(xml: &str) -> Result<AgileKeyEncryptor, DecryptError> {
    let tag = find_password_encrypted_key(xml)
        .ok_or_else(|| DecryptError::Corrupt("missing <p:encryptedKey>".into()))?;

    let cipher = xml_attr(tag, "cipherAlgorithm")
        .ok_or_else(|| DecryptError::Corrupt("missing encryptedKey cipherAlgorithm".into()))?;
    if !cipher.eq_ignore_ascii_case("AES") {
        return Err(DecryptError::Unsupported(format!(
            "encryptedKey cipher {cipher}"
        )));
    }
    let chaining = xml_attr(tag, "cipherChaining").unwrap_or("ChainingModeCBC");
    if !chaining.eq_ignore_ascii_case("ChainingModeCBC") {
        return Err(DecryptError::Unsupported(format!(
            "encryptedKey chaining {chaining}"
        )));
    }
    let spin_count: u32 = xml_attr(tag, "spinCount")
        .ok_or_else(|| DecryptError::Corrupt("missing spinCount".into()))?
        .parse()
        .map_err(|_| DecryptError::Corrupt("invalid spinCount".into()))?;
    let block_size = parse_usize_attr(tag, "blockSize")?;
    let key_bits = parse_usize_attr(tag, "keyBits")?;
    if !key_bits.is_multiple_of(8) {
        return Err(DecryptError::Corrupt(
            "encryptedKey keyBits not byte-aligned".into(),
        ));
    }
    let hash_name = xml_attr(tag, "hashAlgorithm")
        .ok_or_else(|| DecryptError::Corrupt("missing encryptedKey hashAlgorithm".into()))?;
    let hash_alg = HashAlg::from_name(hash_name)?;
    let hash_size = match xml_attr(tag, "hashSize") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| DecryptError::Corrupt("invalid hashSize".into()))?,
        None => hash_alg.output_len(),
    };
    if hash_size != hash_alg.output_len() {
        return Err(DecryptError::Corrupt(format!(
            "encryptedKey hashSize {hash_size} does not match {hash_name} output length {}",
            hash_alg.output_len()
        )));
    }
    let salt = parse_b64_attr(tag, "saltValue")?;
    let salt_size = match xml_attr(tag, "saltSize") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| DecryptError::Corrupt("invalid saltSize".into()))?,
        None => salt.len(),
    };
    if salt_size == 0 || salt_size != salt.len() {
        return Err(DecryptError::Corrupt(format!(
            "encryptedKey saltSize {salt_size} does not match salt length {}",
            salt.len()
        )));
    }
    let encrypted_verifier_hash_input = parse_b64_attr(tag, "encryptedVerifierHashInput")?;
    let encrypted_verifier_hash_value = parse_b64_attr(tag, "encryptedVerifierHashValue")?;
    let encrypted_key_value = parse_b64_attr(tag, "encryptedKeyValue")?;

    Ok(AgileKeyEncryptor {
        spin_count,
        block_size,
        key_bytes: key_bits / 8,
        salt_size,
        hash_size,
        hash_alg,
        salt,
        encrypted_verifier_hash_input,
        encrypted_verifier_hash_value,
        encrypted_key_value,
    })
}

fn find_password_encrypted_key(xml: &str) -> Option<&str> {
    const PASSWORD_URI: &str = "http://schemas.microsoft.com/office/2006/keyEncryptor/password";
    let mut rest = xml;
    let mut saw_key_encryptor = false;
    while let Some(pos) = rest.find("<keyEncryptor") {
        let after = &rest[pos + "<keyEncryptor".len()..];
        if !after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
            rest = after;
            continue;
        }
        saw_key_encryptor = true;
        let tag_end = after.find('>')?;
        let attrs = &after[..tag_end];
        let body = &after[tag_end + 1..];
        if attrs.ends_with('/') {
            rest = body;
            continue;
        }
        let block_end = body.find("</keyEncryptor>").unwrap_or(body.len());
        let block = &body[..block_end];
        let is_password =
            xml_attr(attrs, "uri").is_some_and(|uri| uri.eq_ignore_ascii_case(PASSWORD_URI));
        if is_password
            && let Some(tag) = find_xml_tag(block, "p:encryptedKey")
                .or_else(|| find_xml_tag(block, "encryptedKey"))
        {
            return Some(tag);
        }
        rest = &body[block_end..];
    }
    if saw_key_encryptor {
        None
    } else {
        find_xml_tag(xml, "p:encryptedKey").or_else(|| find_xml_tag(xml, "encryptedKey"))
    }
}

fn find_xml_tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("<{name}");
    let mut rest = xml;
    while let Some(pos) = rest.find(&needle) {
        let after = &rest[pos + needle.len()..];
        if after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
            let end = after.find('>')?;
            return Some(&after[..end]);
        }
        rest = after;
    }
    None
}

fn xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    while let Some(pos) = rest.find(name) {
        let before = &rest[..pos];
        let boundary_ok = before.is_empty() || before.ends_with(|c: char| c.is_ascii_whitespace());
        let after = &rest[pos + name.len()..];
        if boundary_ok && let Some(after_eq) = after.strip_prefix('=') {
            let mut chars = after_eq.chars();
            if let Some(quote @ ('"' | '\'')) = chars.next() {
                let inner = chars.as_str();
                let end = inner.find(quote)?;
                return Some(&inner[..end]);
            }
        }
        rest = after;
    }
    None
}

fn parse_usize_attr(tag: &str, name: &str) -> Result<usize, DecryptError> {
    xml_attr(tag, name)
        .ok_or_else(|| DecryptError::Corrupt(format!("missing {name}")))?
        .parse()
        .map_err(|_| DecryptError::Corrupt(format!("invalid {name}")))
}

fn parse_b64_attr(tag: &str, name: &str) -> Result<Vec<u8>, DecryptError> {
    let raw =
        xml_attr(tag, name).ok_or_else(|| DecryptError::Corrupt(format!("missing {name}")))?;
    BASE64
        .decode(raw.trim())
        .map_err(|_| DecryptError::Corrupt(format!("invalid base64 in {name}")))
}

// ---------------------------------------------------------------------------
// MS-OFFCRYPTO Standard Encryption (2.2 / 3.2 / 4.2)
// ---------------------------------------------------------------------------

fn decrypt_standard(
    data: &[u8],
    encrypted_package: &[u8],
    password_utf16: &[u8],
) -> Result<Zeroizing<Vec<u8>>, DecryptError> {
    if data.len() < 4 {
        return Err(DecryptError::Corrupt("standard headerSize missing".into()));
    }
    let header_size = usize::try_from(u32_le(data, 0)?)
        .map_err(|_| DecryptError::Corrupt("headerSize overflow".into()))?;
    let header = data
        .get(
            4..4usize
                .checked_add(header_size)
                .ok_or_else(|| DecryptError::Corrupt("header overflow".into()))?,
        )
        .ok_or_else(|| DecryptError::Corrupt("standard EncryptionHeader truncated".into()))?;
    if header.len() < 24 {
        return Err(DecryptError::Corrupt(
            "standard EncryptionHeader too short".into(),
        ));
    }

    let alg_id = u32_le(header, 8)?;
    let alg_id_hash = u32_le(header, 12)?;
    let key_size_bits = u32_le(header, 16)?;

    // 0x0000_660E = AES-128, 0x0000_660F = AES-192, 0x0000_6610 = AES-256
    if !matches!(alg_id, 0x660e..=0x6610) {
        return Err(DecryptError::Unsupported(format!(
            "standard cipher alg_id 0x{alg_id:x}"
        )));
    }
    // 0 or 0x0000_8004 = SHA-1
    if !matches!(alg_id_hash, 0 | 0x8004) {
        return Err(DecryptError::Unsupported(format!(
            "standard hash alg_id 0x{alg_id_hash:x}"
        )));
    }
    let key_bytes = match key_size_bits {
        0 => match alg_id {
            0x660e => 16,
            0x660f => 24,
            0x6610 => 32,
            _ => unreachable!("alg_id validated above"),
        },
        128 => 16,
        192 => 24,
        256 => 32,
        other => {
            return Err(DecryptError::Unsupported(format!(
                "standard key size {other} bits"
            )));
        }
    };

    let verifier_start = 4 + header_size;
    let verifier = data
        .get(verifier_start..)
        .ok_or_else(|| DecryptError::Corrupt("standard EncryptionVerifier missing".into()))?;
    if verifier.len() < 4 + 16 + 16 + 4 + 32 {
        return Err(DecryptError::Corrupt(
            "standard EncryptionVerifier too short".into(),
        ));
    }
    let salt_size = usize::try_from(u32_le(verifier, 0)?)
        .map_err(|_| DecryptError::Corrupt("saltSize overflow".into()))?;
    if salt_size != 16 {
        return Err(DecryptError::Unsupported(format!(
            "standard salt size {salt_size}"
        )));
    }
    let salt = &verifier[4..20];
    let encrypted_verifier = &verifier[20..36];
    let verifier_hash_size = usize::try_from(u32_le(verifier, 36)?)
        .map_err(|_| DecryptError::Corrupt("verifierHashSize overflow".into()))?;
    if verifier_hash_size != HashAlg::Sha1.output_len() {
        return Err(DecryptError::Corrupt(format!(
            "standard verifierHashSize {verifier_hash_size} does not match SHA-1 output length {}",
            HashAlg::Sha1.output_len()
        )));
    }
    let encrypted_verifier_hash = &verifier[40..72];

    let key = derive_standard_key(salt, password_utf16, key_bytes);

    let dec_verifier = aes_ecb_decrypt(&key, encrypted_verifier)?;
    let dec_verifier_hash = aes_ecb_decrypt(&key, encrypted_verifier_hash)?;
    let expected_hash = HashAlg::Sha1.digest(&[&dec_verifier]);
    let Some(actual_hash) = dec_verifier_hash.get(..verifier_hash_size) else {
        return Err(DecryptError::Corrupt(
            "standard verifier hash truncated".into(),
        ));
    };
    if !ct_eq(&expected_hash, actual_hash) {
        return Err(DecryptError::WrongPassword);
    }

    if encrypted_package.len() < 8 {
        return Err(DecryptError::Corrupt("EncryptedPackage too short".into()));
    }
    let total_size = usize::try_from(u64_le(encrypted_package, 0)?)
        .ok()
        .filter(|&n| n <= MAX_PACKAGE_BYTES)
        .ok_or_else(|| DecryptError::Corrupt("EncryptedPackage size out of range".into()))?;
    let ciphertext = &encrypted_package[8..];
    if ciphertext.len() < total_size {
        return Err(DecryptError::Corrupt(
            "EncryptedPackage shorter than declared size".into(),
        ));
    }
    let mut out = aes_ecb_decrypt(&key, ciphertext)?;
    out.truncate(total_size);
    Ok(out)
}

/// MS-OFFCRYPTO 2.3.4.7 key derivation for Standard Encryption.
fn derive_standard_key(salt: &[u8], password_utf16: &[u8], key_bytes: usize) -> Zeroizing<Vec<u8>> {
    const ITERATIONS: u32 = 50_000;
    let mut h = HashAlg::Sha1.digest(&[salt, password_utf16]);
    for i in 0..ITERATIONS {
        let iter = i.to_le_bytes();
        h = HashAlg::Sha1.digest(&[&iter, &h]);
    }
    let h_block = HashAlg::Sha1.digest(&[&h, &0u32.to_le_bytes()]);

    let mut x1_in = Zeroizing::new([0x36u8; 64]);
    let mut x2_in = Zeroizing::new([0x5cu8; 64]);
    for (i, &b) in h_block.iter().enumerate() {
        x1_in[i] ^= b;
        x2_in[i] ^= b;
    }
    let x1 = HashAlg::Sha1.digest(&[x1_in.as_slice()]);
    let x2 = HashAlg::Sha1.digest(&[x2_in.as_slice()]);

    let mut x3 = Zeroizing::new(Vec::with_capacity(x1.len() + x2.len()));
    x3.extend_from_slice(&x1);
    x3.extend_from_slice(&x2);
    x3.truncate(key_bytes);
    x3
}

// ---------------------------------------------------------------------------
// Minimal CFB (OLE2 Compound File Binary) reader
// ---------------------------------------------------------------------------

struct DirEntry {
    name: String,
    entry_type: u8,
    start_sector: u32,
    stream_size: u64,
}

struct Cfb<'a> {
    data: &'a [u8],
    sector_size: usize,
    mini_sector_size: usize,
    mini_cutoff: u64,
    fat: Vec<u32>,
    minifat: Vec<u32>,
    entries: Vec<DirEntry>,
}

impl<'a> Cfb<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, DecryptError> {
        if data.len() < 512 || !is_cfb(data) {
            return Err(DecryptError::Corrupt("invalid CFB header".into()));
        }
        let sector_shift = u16_le(data, 30)?;
        let sector_size = 1usize
            .checked_shl(u32::from(sector_shift))
            .filter(|&s| s == 512 || s == 4096)
            .ok_or_else(|| DecryptError::Corrupt("unsupported CFB sector size".into()))?;
        let mini_shift = u16_le(data, 32)?;
        let mini_sector_size = 1usize
            .checked_shl(u32::from(mini_shift))
            .filter(|&s| s == 64)
            .ok_or_else(|| DecryptError::Corrupt("unsupported CFB mini sector size".into()))?;

        let num_fat_sectors = usize::try_from(u32_le(data, 44)?)
            .map_err(|_| DecryptError::Corrupt("FAT sector count overflow".into()))?;
        let first_dir_sector = u32_le(data, 48)?;
        let mini_cutoff = u64::from(u32_le(data, 56)?);
        let first_minifat_sector = u32_le(data, 60)?;
        let num_minifat_sectors = usize::try_from(u32_le(data, 64)?)
            .map_err(|_| DecryptError::Corrupt("MiniFAT sector count overflow".into()))?;
        let mut difat_sector = u32_le(data, 68)?;
        let num_difat_sectors = usize::try_from(u32_le(data, 72)?)
            .map_err(|_| DecryptError::Corrupt("DIFAT sector count overflow".into()))?;

        let total_sectors = data
            .len()
            .checked_sub(sector_size)
            .ok_or_else(|| DecryptError::Corrupt("CFB file shorter than header".into()))?
            / sector_size;
        if num_fat_sectors > total_sectors {
            return Err(DecryptError::Corrupt(
                "FAT sector count exceeds file size".into(),
            ));
        }

        // Gather FAT sector indices from inline header DIFAT (109 entries) + DIFAT chain.
        let mut fat_sectors = Vec::with_capacity(num_fat_sectors);
        for i in 0..109 {
            if fat_sectors.len() >= num_fat_sectors {
                break;
            }
            let s = u32_le(data, 76 + i * 4)?;
            if s != FREESECT && s <= MAX_REGULAR_SECTOR {
                fat_sectors.push(s);
            }
        }
        let entries_per_sector = sector_size / 4;
        let max_difat_sectors = num_difat_sectors.min(total_sectors);
        let mut seen_difat = std::collections::HashSet::new();
        while difat_sector != ENDOFCHAIN
            && difat_sector != FREESECT
            && fat_sectors.len() < num_fat_sectors
            && seen_difat.len() < max_difat_sectors
        {
            if !seen_difat.insert(difat_sector) {
                return Err(DecryptError::Corrupt("DIFAT chain cycle detected".into()));
            }
            let sec = sector_slice(data, sector_size, difat_sector)?;
            for i in 0..(entries_per_sector - 1) {
                if fat_sectors.len() >= num_fat_sectors {
                    break;
                }
                let s = u32_le(sec, i * 4)?;
                if s != FREESECT && s <= MAX_REGULAR_SECTOR {
                    fat_sectors.push(s);
                }
            }
            difat_sector = u32_le(sec, (entries_per_sector - 1) * 4)?;
        }
        fat_sectors.truncate(num_fat_sectors);

        let fat_cap = fat_sectors
            .len()
            .checked_mul(entries_per_sector)
            .ok_or_else(|| DecryptError::Corrupt("FAT table size overflow".into()))?;
        let mut fat = Vec::with_capacity(fat_cap);
        for &sec_idx in &fat_sectors {
            let sec = sector_slice(data, sector_size, sec_idx)?;
            for i in 0..entries_per_sector {
                fat.push(u32_le(sec, i * 4)?);
            }
        }

        // Read directory stream via FAT.
        let dir_bytes = read_chain(data, sector_size, &fat, first_dir_sector, MAX_PACKAGE_BYTES)?;
        let mut entries = Vec::new();
        for chunk in dir_bytes.as_chunks::<128>().0 {
            let entry_type = chunk[66];
            if entry_type == 0 {
                continue;
            }
            let name_len = usize::from(u16_le(chunk, 64)?);
            let name_bytes_len = name_len.saturating_sub(2).min(62);
            let mut units = Vec::with_capacity(name_bytes_len / 2);
            for &pair in chunk[..name_bytes_len].as_chunks::<2>().0 {
                units.push(u16::from_le_bytes(pair));
            }
            let name = String::from_utf16_lossy(&units);
            let start_sector = u32_le(chunk, 116)?;
            let raw_size = u64_le(chunk, 120)?;
            // In v3 CFB (512-byte sectors), upper 32 bits of stream size can be garbage.
            let stream_size = if sector_size == 512 {
                raw_size & 0xffff_ffff
            } else {
                raw_size
            };
            entries.push(DirEntry {
                name,
                entry_type,
                start_sector,
                stream_size,
            });
        }

        // Read MiniFAT if present.
        let mut minifat = Vec::new();
        if first_minifat_sector != ENDOFCHAIN && num_minifat_sectors > 0 {
            let mf_bytes = read_chain(
                data,
                sector_size,
                &fat,
                first_minifat_sector,
                MAX_PACKAGE_BYTES,
            )?;
            for &chunk in mf_bytes.as_chunks::<4>().0 {
                minifat.push(u32::from_le_bytes(chunk));
            }
        }

        Ok(Self {
            data,
            sector_size,
            mini_sector_size,
            mini_cutoff,
            fat,
            minifat,
            entries,
        })
    }

    fn find_stream(&self, name: &str) -> Option<&DirEntry> {
        self.entries
            .iter()
            .find(|e| e.entry_type == 2 && e.name.eq_ignore_ascii_case(name))
    }

    fn has_stream(&self, name: &str) -> bool {
        self.find_stream(name).is_some()
    }

    fn read_stream(&self, name: &str) -> Result<Option<Vec<u8>>, DecryptError> {
        let Some(entry) = self.find_stream(name) else {
            return Ok(None);
        };
        let size = usize::try_from(entry.stream_size)
            .ok()
            .filter(|&n| n <= MAX_PACKAGE_BYTES)
            .ok_or_else(|| DecryptError::Corrupt(format!("stream `{name}` too large")))?;
        if size == 0 || entry.start_sector == ENDOFCHAIN || entry.start_sector == NOSTREAM {
            return Ok(Some(Vec::new()));
        }

        let mut bytes = if entry.stream_size < self.mini_cutoff {
            let root = self
                .entries
                .iter()
                .find(|e| e.entry_type == 5)
                .ok_or_else(|| DecryptError::Corrupt("missing CFB root entry".into()))?;
            let mini_stream = read_chain(
                self.data,
                self.sector_size,
                &self.fat,
                root.start_sector,
                MAX_PACKAGE_BYTES,
            )?;
            read_mini_chain(
                &mini_stream,
                self.mini_sector_size,
                &self.minifat,
                entry.start_sector,
                size,
            )?
        } else {
            read_chain(
                self.data,
                self.sector_size,
                &self.fat,
                entry.start_sector,
                size,
            )?
        };
        bytes.truncate(size);
        Ok(Some(bytes))
    }
}

fn sector_slice(data: &[u8], sector_size: usize, sector: u32) -> Result<&[u8], DecryptError> {
    let idx = usize::try_from(sector)
        .map_err(|_| DecryptError::Corrupt("sector index overflow".into()))?;
    // Header is 512 bytes for v3, 4096 bytes for v4 (one sector_size).
    let offset = idx
        .checked_add(1)
        .and_then(|n| n.checked_mul(sector_size))
        .ok_or_else(|| DecryptError::Corrupt("sector offset overflow".into()))?;
    let end = offset
        .checked_add(sector_size)
        .ok_or_else(|| DecryptError::Corrupt("sector end overflow".into()))?;
    data.get(offset..end)
        .ok_or_else(|| DecryptError::Corrupt("sector out of bounds".into()))
}

fn read_chain(
    data: &[u8],
    sector_size: usize,
    fat: &[u32],
    start: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, DecryptError> {
    let mut out = Vec::new();
    let mut cur = start;
    let mut steps = 0usize;
    let max_steps = fat.len().saturating_add(1);
    while cur != ENDOFCHAIN && cur != FREESECT {
        if steps >= max_steps {
            return Err(DecryptError::Corrupt("FAT chain cycle detected".into()));
        }
        let sec = sector_slice(data, sector_size, cur)?;
        out.extend_from_slice(sec);
        if out.len() >= max_bytes {
            break;
        }
        cur = *fat
            .get(
                usize::try_from(cur)
                    .map_err(|_| DecryptError::Corrupt("FAT index overflow".into()))?,
            )
            .ok_or_else(|| DecryptError::Corrupt("FAT index out of bounds".into()))?;
        steps += 1;
    }
    Ok(out)
}

fn read_mini_chain(
    mini_stream: &[u8],
    mini_sector_size: usize,
    minifat: &[u32],
    start: u32,
    max_bytes: usize,
) -> Result<Vec<u8>, DecryptError> {
    let mut out = Vec::new();
    let mut cur = start;
    let mut steps = 0usize;
    let max_steps = minifat.len().saturating_add(1);
    while cur != ENDOFCHAIN && cur != FREESECT {
        if steps >= max_steps {
            return Err(DecryptError::Corrupt("MiniFAT chain cycle detected".into()));
        }
        let idx = usize::try_from(cur)
            .map_err(|_| DecryptError::Corrupt("mini sector index overflow".into()))?;
        let offset = idx
            .checked_mul(mini_sector_size)
            .ok_or_else(|| DecryptError::Corrupt("mini sector offset overflow".into()))?;
        let end = offset
            .checked_add(mini_sector_size)
            .ok_or_else(|| DecryptError::Corrupt("mini sector end overflow".into()))?;
        let sec = mini_stream
            .get(offset..end)
            .ok_or_else(|| DecryptError::Corrupt("mini sector out of bounds".into()))?;
        out.extend_from_slice(sec);
        if out.len() >= max_bytes {
            break;
        }
        cur = *minifat
            .get(idx)
            .ok_or_else(|| DecryptError::Corrupt("MiniFAT index out of bounds".into()))?;
        steps += 1;
    }
    Ok(out)
}

fn u16_le(bytes: &[u8], offset: usize) -> Result<u16, DecryptError> {
    let pair = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| DecryptError::Corrupt("truncated u16".into()))?;
    Ok(u16::from_le_bytes([pair[0], pair[1]]))
}

fn u32_le(bytes: &[u8], offset: usize) -> Result<u32, DecryptError> {
    let quad = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| DecryptError::Corrupt("truncated u32".into()))?;
    Ok(u32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]]))
}

fn u64_le(bytes: &[u8], offset: usize) -> Result<u64, DecryptError> {
    let oct = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| DecryptError::Corrupt("truncated u64".into()))?;
    Ok(u64::from_le_bytes([
        oct[0], oct[1], oct[2], oct[3], oct[4], oct[5], oct[6], oct[7],
    ]))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use aes::cipher::BlockCipherEncrypt;
    use stockwise_venues::secrets::MemoryKeyring;

    // -----------------------------------------------------------------------
    // Minimal synthetic CFB builder (v3, 512-byte sectors) for offline tests
    // -----------------------------------------------------------------------

    pub(in crate::cli::holdings) fn build_cfb(streams: &[(&str, &[u8])]) -> Vec<u8> {
        let sector_size = 512usize;
        let mut sectors: Vec<Vec<u8>> = Vec::new();
        let mut fat: Vec<u32> = Vec::new();

        let alloc_chain = |data: &[u8], sectors: &mut Vec<Vec<u8>>, fat: &mut Vec<u32>| -> u32 {
            if data.is_empty() {
                return ENDOFCHAIN;
            }
            let start = sectors.len() as u32;
            let chunks: Vec<&[u8]> = data.chunks(sector_size).collect();
            for (i, chunk) in chunks.iter().enumerate() {
                let mut sec = vec![0u8; sector_size];
                sec[..chunk.len()].copy_from_slice(chunk);
                sectors.push(sec);
                let next = if i + 1 < chunks.len() {
                    start + i as u32 + 1
                } else {
                    ENDOFCHAIN
                };
                fat.push(next);
            }
            start
        };

        // Allocate stream data (always force regular FAT by setting mini_cutoff = 0).
        let mut dir_entries = Vec::new();
        // Root entry (type 5).
        dir_entries.push(make_dir_entry("Root Entry", 5, ENDOFCHAIN, 0));
        for &(name, bytes) in streams {
            let start = alloc_chain(bytes, &mut sectors, &mut fat);
            dir_entries.push(make_dir_entry(name, 2, start, bytes.len() as u64));
        }

        // Directory sector(s).
        let mut dir_bytes = Vec::with_capacity(dir_entries.len() * 128);
        for e in &dir_entries {
            dir_bytes.extend_from_slice(e);
        }
        let first_dir = alloc_chain(&dir_bytes, &mut sectors, &mut fat);

        // FAT sector (single sector handles up to 128 sectors = 64 KB).
        let fat_sector_idx = sectors.len() as u32;
        fat.push(0xffff_fffd); // FATSECT
        let mut fat_sec = vec![0xffu8; sector_size];
        for (i, &val) in fat.iter().enumerate() {
            fat_sec[i * 4..(i + 1) * 4].copy_from_slice(&val.to_le_bytes());
        }
        sectors.push(fat_sec);

        // Header.
        let mut header = vec![0u8; sector_size];
        header[..8].copy_from_slice(&CFB_SIGNATURE);
        header[24..26].copy_from_slice(&0x003eu16.to_le_bytes()); // minor version
        header[26..28].copy_from_slice(&0x0003u16.to_le_bytes()); // v3
        header[28..30].copy_from_slice(&0xfffeu16.to_le_bytes()); // little-endian
        header[30..32].copy_from_slice(&9u16.to_le_bytes()); // 512 bytes
        header[32..34].copy_from_slice(&6u16.to_le_bytes()); // 64-byte mini sector
        header[44..48].copy_from_slice(&1u32.to_le_bytes()); // num FAT sectors
        header[48..52].copy_from_slice(&first_dir.to_le_bytes());
        header[56..60].copy_from_slice(&0u32.to_le_bytes()); // mini_cutoff = 0 (all in regular FAT)
        header[60..64].copy_from_slice(&ENDOFCHAIN.to_le_bytes()); // first minifat
        header[64..68].copy_from_slice(&0u32.to_le_bytes()); // num minifat
        header[68..72].copy_from_slice(&ENDOFCHAIN.to_le_bytes()); // first difat
        header[72..76].copy_from_slice(&0u32.to_le_bytes()); // num difat
        for i in 0..109 {
            let val = if i == 0 { fat_sector_idx } else { FREESECT };
            header[76 + i * 4..76 + (i + 1) * 4].copy_from_slice(&val.to_le_bytes());
        }

        let mut out = Vec::with_capacity((sectors.len() + 1) * sector_size);
        out.extend_from_slice(&header);
        for sec in sectors {
            out.extend_from_slice(&sec);
        }
        out
    }

    fn make_dir_entry(name: &str, entry_type: u8, start_sector: u32, size: u64) -> [u8; 128] {
        let mut e = [0u8; 128];
        let mut utf16 = Vec::new();
        for u in name.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        utf16.extend_from_slice(&[0, 0]);
        e[..utf16.len()].copy_from_slice(&utf16);
        e[64..66].copy_from_slice(&(utf16.len() as u16).to_le_bytes());
        e[66] = entry_type;
        e[67] = 1; // black node
        e[68..72].copy_from_slice(&NOSTREAM.to_le_bytes());
        e[72..76].copy_from_slice(&NOSTREAM.to_le_bytes());
        e[76..80].copy_from_slice(&NOSTREAM.to_le_bytes());
        e[116..120].copy_from_slice(&start_sector.to_le_bytes());
        e[120..128].copy_from_slice(&size.to_le_bytes());
        e
    }

    fn aes_encrypt_block(key: &[u8], block: &mut [u8; 16]) {
        let arr = block.into();
        match key.len() {
            16 => Aes128::new_from_slice(key).unwrap().encrypt_block(arr),
            24 => Aes192::new_from_slice(key).unwrap().encrypt_block(arr),
            32 => Aes256::new_from_slice(key).unwrap().encrypt_block(arr),
            _ => panic!("bad key len"),
        }
    }

    fn aes_cbc_encrypt(key: &[u8], iv: &[u8], plain: &[u8]) -> Vec<u8> {
        let mut padded = plain.to_vec();
        let rem = padded.len() % 16;
        if rem != 0 {
            padded.resize(padded.len() + (16 - rem), 0);
        }
        let mut out = Vec::with_capacity(padded.len());
        let mut prev: [u8; 16] = iv.try_into().unwrap();
        for &chunk in padded.as_chunks::<16>().0 {
            let mut block = chunk;
            for (b, &p) in block.iter_mut().zip(prev.iter()) {
                *b ^= p;
            }
            aes_encrypt_block(key, &mut block);
            out.extend_from_slice(&block);
            prev = block;
        }
        out
    }

    fn aes_ecb_encrypt(key: &[u8], plain: &[u8]) -> Vec<u8> {
        let mut padded = plain.to_vec();
        let rem = padded.len() % 16;
        if rem != 0 {
            padded.resize(padded.len() + (16 - rem), 0);
        }
        let mut out = Vec::with_capacity(padded.len());
        for &chunk in padded.as_chunks::<16>().0 {
            let mut block = chunk;
            aes_encrypt_block(key, &mut block);
            out.extend_from_slice(&block);
        }
        out
    }

    fn build_agile_encrypted_cfb(
        plaintext: &[u8],
        password: &str,
        hash_alg: HashAlg,
        hash_name: &str,
        key_bits: usize,
        spin_count: u32,
    ) -> Vec<u8> {
        let key_bytes = key_bits / 8;
        let block_size = 16usize;
        let kd_salt = [0x11u8; 16];
        let ke_salt = [0x22u8; 16];
        let pkg_key: Vec<u8> = (0..key_bytes)
            .map(|i| 0x40u8.wrapping_add(i as u8))
            .collect();
        let verifier_input = [0x55u8; 16];
        let verifier_hash = hash_alg.digest(&[&verifier_input]);

        let pw = encode_utf16le(password);
        let mut h = hash_alg.digest(&[&ke_salt, &pw]);
        for i in 0..spin_count {
            h = hash_alg.digest(&[&i.to_le_bytes(), &h]);
        }
        let derive = |bk: &[u8]| fit_block(hash_alg.digest(&[&h, bk]), key_bytes);

        let enc_vhi = aes_cbc_encrypt(
            &derive(&BLOCK_KEY_VERIFIER_HASH_INPUT),
            &ke_salt,
            &verifier_input,
        );
        let enc_vhv = aes_cbc_encrypt(
            &derive(&BLOCK_KEY_VERIFIER_HASH_VALUE),
            &ke_salt,
            &verifier_hash,
        );
        let enc_kv = aes_cbc_encrypt(&derive(&BLOCK_KEY_ENCRYPTED_KEY), &ke_salt, &pkg_key);

        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<encryption xmlns="http://schemas.microsoft.com/office/2006/encryption" xmlns:p="http://schemas.microsoft.com/office/2006/keyEncryptor/password">
  <keyData saltSize="16" blockSize="{block_size}" keyBits="{key_bits}" hashSize="{hash_size}" cipherAlgorithm="AES" cipherChaining="ChainingModeCBC" hashAlgorithm="{hash_name}" saltValue="{kd_salt_b64}"/>
  <keyEncryptors>
    <keyEncryptor uri="http://schemas.microsoft.com/office/2006/keyEncryptor/password">
      <p:encryptedKey spinCount="{spin_count}" saltSize="16" blockSize="{block_size}" keyBits="{key_bits}" hashSize="{hash_size}" cipherAlgorithm="AES" cipherChaining="ChainingModeCBC" hashAlgorithm="{hash_name}" saltValue="{ke_salt_b64}" encryptedVerifierHashInput="{vhi_b64}" encryptedVerifierHashValue="{vhv_b64}" encryptedKeyValue="{kv_b64}"/>
    </keyEncryptor>
  </keyEncryptors>
</encryption>"#,
            hash_size = hash_alg.output_len(),
            kd_salt_b64 = BASE64.encode(kd_salt),
            ke_salt_b64 = BASE64.encode(ke_salt),
            vhi_b64 = BASE64.encode(enc_vhi),
            vhv_b64 = BASE64.encode(enc_vhv),
            kv_b64 = BASE64.encode(enc_kv),
        );

        let mut info = Vec::new();
        info.extend_from_slice(&4u16.to_le_bytes()); // major
        info.extend_from_slice(&4u16.to_le_bytes()); // minor
        info.extend_from_slice(&0x40u32.to_le_bytes()); // flags = fAgile
        info.extend_from_slice(xml.as_bytes());

        let mut pkg = Vec::new();
        pkg.extend_from_slice(&(plaintext.len() as u64).to_le_bytes());
        for (seg_idx, segment) in plaintext.chunks(4096).enumerate() {
            let iv = fit_block(
                hash_alg.digest(&[&kd_salt, &(seg_idx as u32).to_le_bytes()]),
                block_size,
            );
            pkg.extend_from_slice(&aes_cbc_encrypt(&pkg_key, &iv, segment));
        }

        build_cfb(&[("EncryptionInfo", &info), ("EncryptedPackage", &pkg)])
    }

    fn build_standard_encrypted_cfb(plaintext: &[u8], password: &str, key_bits: u32) -> Vec<u8> {
        let key_bytes = (key_bits / 8) as usize;
        let salt = [0x33u8; 16];
        let pw = encode_utf16le(password);
        let key = derive_standard_key(&salt, &pw, key_bytes);

        let verifier = [0x77u8; 16];
        let verifier_hash = HashAlg::Sha1.digest(&[&verifier]);
        let mut vh_padded = [0u8; 32];
        vh_padded[..verifier_hash.len()].copy_from_slice(&verifier_hash);

        let enc_verifier = aes_ecb_encrypt(&key, &verifier);
        let enc_verifier_hash = aes_ecb_encrypt(&key, &vh_padded);

        let alg_id: u32 = match key_bits {
            128 => 0x660e,
            192 => 0x660f,
            256 => 0x6610,
            _ => panic!("bad key_bits"),
        };

        let mut header = vec![0u8; 32];
        header[0..4].copy_from_slice(&0x24u32.to_le_bytes()); // flags
        header[8..12].copy_from_slice(&alg_id.to_le_bytes());
        header[12..16].copy_from_slice(&0x8004u32.to_le_bytes()); // SHA-1
        header[16..20].copy_from_slice(&key_bits.to_le_bytes());

        let mut info = Vec::new();
        info.extend_from_slice(&3u16.to_le_bytes()); // major
        info.extend_from_slice(&2u16.to_le_bytes()); // minor
        info.extend_from_slice(&0x24u32.to_le_bytes()); // flags
        info.extend_from_slice(&(header.len() as u32).to_le_bytes());
        info.extend_from_slice(&header);
        info.extend_from_slice(&16u32.to_le_bytes()); // saltSize
        info.extend_from_slice(&salt);
        info.extend_from_slice(&enc_verifier);
        info.extend_from_slice(&20u32.to_le_bytes()); // verifierHashSize
        info.extend_from_slice(&enc_verifier_hash);

        let mut pkg = Vec::new();
        pkg.extend_from_slice(&(plaintext.len() as u64).to_le_bytes());
        pkg.extend_from_slice(&aes_ecb_encrypt(&key, plaintext));

        build_cfb(&[("EncryptionInfo", &info), ("EncryptedPackage", &pkg)])
    }

    #[test]
    fn agile_aes256_sha512_roundtrip_and_wrong_password() {
        let payload = b"PK\x03\x04hello encrypted groww workbook!";
        let cfb =
            build_agile_encrypted_cfb(payload, "ABCDE1234F", HashAlg::Sha512, "SHA512", 256, 100);
        assert!(is_cfb(&cfb));
        assert!(is_encrypted_ooxml(&cfb));

        let decrypted = decrypt_ooxml(&cfb, "ABCDE1234F").expect("decrypt ok");
        assert_eq!(decrypted.as_slice(), payload);

        let err = decrypt_ooxml(&cfb, "WRONG1234F").unwrap_err();
        assert_eq!(err, DecryptError::WrongPassword);
        assert!(!err.to_string().contains("WRONG1234F"));
    }

    #[test]
    fn agile_aes128_sha1_roundtrip_multi_segment() {
        let mut payload = Vec::with_capacity(5000);
        payload.extend_from_slice(b"PK\x03\x04");
        for i in 0..4996usize {
            payload.push((i % 251) as u8);
        }
        let cfb = build_agile_encrypted_cfb(&payload, "Pass@2026", HashAlg::Sha1, "SHA1", 128, 50);
        let decrypted = decrypt_ooxml(&cfb, "Pass@2026").expect("decrypt ok");
        assert_eq!(decrypted.as_slice(), payload.as_slice());
        assert_eq!(
            decrypt_ooxml(&cfb, "pass@2026").unwrap_err(),
            DecryptError::WrongPassword
        );
    }

    #[test]
    fn standard_aes128_sha1_roundtrip_and_wrong_password() {
        let payload = b"PK\x03\x04standard encrypted zerodha workbook!";
        let cfb = build_standard_encrypted_cfb(payload, "PAN12345X", 128);
        assert!(is_encrypted_ooxml(&cfb));

        let decrypted = decrypt_ooxml(&cfb, "PAN12345X").expect("decrypt ok");
        assert_eq!(decrypted.as_slice(), payload);
        assert_eq!(
            decrypt_ooxml(&cfb, "WRONG").unwrap_err(),
            DecryptError::WrongPassword
        );
    }

    #[test]
    fn cfb_without_encryption_streams_reports_not_encrypted() {
        let cfb = build_cfb(&[("Workbook", b"legacy xls bytes")]);
        assert!(is_cfb(&cfb));
        assert!(!is_encrypted_ooxml(&cfb));
        assert_eq!(
            decrypt_ooxml(&cfb, "anything").unwrap_err(),
            DecryptError::NotEncrypted
        );
    }

    #[test]
    fn keyring_password_resolution_uses_profile_key() {
        let kr = MemoryKeyring::new();
        kr.set(&keyring_account("groww"), "ABCDE1234F").unwrap();

        let pw = resolve_password(false, Some("groww"), "holdings.xlsx", &kr).unwrap();
        assert_eq!(pw.as_str(), "ABCDE1234F");

        let missing = resolve_password(false, Some("zerodha"), "holdings.xlsx", &kr).unwrap_err();
        assert!(missing.contains("zerodha"));
        assert!(!missing.contains("ABCDE1234F"));
    }

    #[derive(Clone, Copy)]
    pub(in crate::cli::holdings) enum TestHash {
        Sha512,
    }

    pub(in crate::cli::holdings) fn build_agile_for_test(
        plaintext: &[u8],
        password: &str,
        hash: TestHash,
    ) -> Vec<u8> {
        match hash {
            TestHash::Sha512 => {
                build_agile_encrypted_cfb(plaintext, password, HashAlg::Sha512, "SHA512", 256, 10)
            }
        }
    }

    #[test]
    fn trim_line_password_strips_crlf_and_rejects_empty() {
        assert_eq!(
            trim_line_password(Zeroizing::new("secret\r\n".into()))
                .unwrap()
                .as_str(),
            "secret"
        );
        assert!(trim_line_password(Zeroizing::new("\n".into())).is_err());
    }

    #[test]
    fn read_password_from_caps_length() {
        let exact = format!("{}\r\n", "a".repeat(MAX_PASSWORD_BYTES));
        let got = read_password_from(exact.as_bytes()).unwrap();
        assert_eq!(got.len(), MAX_PASSWORD_BYTES);

        let too_long = format!("{}\n", "b".repeat(MAX_PASSWORD_BYTES + 1));
        let err = read_password_from(too_long.as_bytes()).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
        assert!(!err.contains("bbb"));

        // Huge stream without newline must also be capped cleanly without OOM.
        let huge = std::io::repeat(b'x');
        let err = read_password_from(huge).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
    }

    #[test]
    fn agile_rejects_hash_size_zero_and_mismatch() {
        let payload = b"PK\x03\x04secret workbook";
        let ke_salt = [0x22u8; 16];
        let kd_salt = [0x11u8; 16];
        let hash_alg = HashAlg::Sha256;
        let verifier_input = [0x55u8; 16];
        let verifier_hash = hash_alg.digest(&[&verifier_input]);
        let pkg_key = [0x44u8; 32];
        let pw = encode_utf16le("RIGHT");
        let h = hash_alg.digest(&[&ke_salt, &pw]);
        let derive = |bk: &[u8]| fit_block(hash_alg.digest(&[&h, bk]), 32);
        let enc_vhi = aes_cbc_encrypt(
            &derive(&BLOCK_KEY_VERIFIER_HASH_INPUT),
            &ke_salt,
            &verifier_input,
        );
        let enc_vhv = aes_cbc_encrypt(
            &derive(&BLOCK_KEY_VERIFIER_HASH_VALUE),
            &ke_salt,
            &verifier_hash,
        );
        let enc_kv = aes_cbc_encrypt(&derive(&BLOCK_KEY_ENCRYPTED_KEY), &ke_salt, &pkg_key);

        for bad_hash_size in ["0", "8", "64", "abc"] {
            let xml = format!(
                r#"<encryption>
  <keyData saltSize="16" blockSize="16" keyBits="256" hashSize="32" cipherAlgorithm="AES" cipherChaining="ChainingModeCBC" hashAlgorithm="SHA256" saltValue="{kd}"/>
  <keyEncryptors>
    <keyEncryptor uri="http://schemas.microsoft.com/office/2006/keyEncryptor/password">
      <p:encryptedKey spinCount="0" saltSize="16" blockSize="16" keyBits="256" hashSize="{bad_hash_size}" cipherAlgorithm="AES" cipherChaining="ChainingModeCBC" hashAlgorithm="SHA256" saltValue="{ke}" encryptedVerifierHashInput="{vhi}" encryptedVerifierHashValue="{vhv}" encryptedKeyValue="{kv}"/>
    </keyEncryptor>
  </keyEncryptors>
</encryption>"#,
                kd = BASE64.encode(kd_salt),
                ke = BASE64.encode(ke_salt),
                vhi = BASE64.encode(&enc_vhi),
                vhv = BASE64.encode(&enc_vhv),
                kv = BASE64.encode(&enc_kv),
            );
            let mut info = Vec::new();
            info.extend_from_slice(&4u16.to_le_bytes());
            info.extend_from_slice(&4u16.to_le_bytes());
            info.extend_from_slice(&0x40u32.to_le_bytes());
            info.extend_from_slice(xml.as_bytes());
            let mut pkg = (payload.len() as u64).to_le_bytes().to_vec();
            let iv = fit_block(hash_alg.digest(&[&kd_salt, &0u32.to_le_bytes()]), 16);
            pkg.extend_from_slice(&aes_cbc_encrypt(&pkg_key, &iv, payload));
            let cfb = build_cfb(&[("EncryptionInfo", &info), ("EncryptedPackage", &pkg)]);

            let err = decrypt_ooxml(&cfb, "ANY_WRONG_PASSWORD").unwrap_err();
            assert!(
                matches!(err, DecryptError::Corrupt(_)),
                "hashSize={bad_hash_size} should be Corrupt, got {err:?}"
            );
        }
    }

    #[test]
    fn agile_non_block_aligned_salt_size_truncates_verifier_input() {
        let payload = b"PK\x03\x04non-aligned salt test";
        let hash_alg = HashAlg::Sha256;
        let kd_salt = [0x11u8; 16];
        let ke_salt = [0x22u8; 20]; // not multiple of 16
        let pkg_key = [0x33u8; 32];
        let verifier_input = [0x55u8; 20]; // padded to 32 bytes when encrypted
        let verifier_hash = hash_alg.digest(&[&verifier_input]);

        let pw = encode_utf16le("PAN99999Z");
        let h = hash_alg.digest(&[&ke_salt, &pw]);
        let derive = |bk: &[u8]| fit_block(hash_alg.digest(&[&h, bk]), 32);
        let iv = &ke_salt[..16];

        let enc_vhi = aes_cbc_encrypt(&derive(&BLOCK_KEY_VERIFIER_HASH_INPUT), iv, &verifier_input);
        let enc_vhv = aes_cbc_encrypt(&derive(&BLOCK_KEY_VERIFIER_HASH_VALUE), iv, &verifier_hash);
        let enc_kv = aes_cbc_encrypt(&derive(&BLOCK_KEY_ENCRYPTED_KEY), iv, &pkg_key);

        let xml = format!(
            r#"<encryption>
  <keyData saltSize="16" blockSize="16" keyBits="256" hashSize="32" cipherAlgorithm="AES" cipherChaining="ChainingModeCBC" hashAlgorithm="SHA256" saltValue="{kd}"/>
  <keyEncryptors>
    <keyEncryptor uri="http://schemas.microsoft.com/office/2006/keyEncryptor/password">
      <p:encryptedKey spinCount="0" saltSize="20" blockSize="16" keyBits="256" hashSize="32" cipherAlgorithm="AES" cipherChaining="ChainingModeCBC" hashAlgorithm="SHA256" saltValue="{ke}" encryptedVerifierHashInput="{vhi}" encryptedVerifierHashValue="{vhv}" encryptedKeyValue="{kv}"/>
    </keyEncryptor>
  </keyEncryptors>
</encryption>"#,
            kd = BASE64.encode(kd_salt),
            ke = BASE64.encode(ke_salt),
            vhi = BASE64.encode(&enc_vhi),
            vhv = BASE64.encode(&enc_vhv),
            kv = BASE64.encode(&enc_kv),
        );
        let mut info = Vec::new();
        info.extend_from_slice(&4u16.to_le_bytes());
        info.extend_from_slice(&4u16.to_le_bytes());
        info.extend_from_slice(&0x40u32.to_le_bytes());
        info.extend_from_slice(xml.as_bytes());
        let mut pkg = (payload.len() as u64).to_le_bytes().to_vec();
        let pkg_iv = fit_block(hash_alg.digest(&[&kd_salt, &0u32.to_le_bytes()]), 16);
        pkg.extend_from_slice(&aes_cbc_encrypt(&pkg_key, &pkg_iv, payload));
        let cfb = build_cfb(&[("EncryptionInfo", &info), ("EncryptedPackage", &pkg)]);

        let dec = decrypt_ooxml(&cfb, "PAN99999Z").expect("decrypt ok");
        assert_eq!(dec.as_slice(), payload);
        assert_eq!(
            decrypt_ooxml(&cfb, "WRONG").unwrap_err(),
            DecryptError::WrongPassword
        );
    }

    #[test]
    fn agile_skips_certificate_key_encryptor_and_supports_single_quotes() {
        let payload = b"PK\x03\x04cert-then-password workbook";
        let hash_alg = HashAlg::Sha256;
        let kd_salt = [0x11u8; 16];
        let ke_salt = [0x22u8; 16];
        let pkg_key = [0x42u8; 16];
        let verifier_input = [0x7au8; 16];
        let verifier_hash = hash_alg.digest(&[&verifier_input]);
        let pw = encode_utf16le("SingleQuote1!");
        let h = hash_alg.digest(&[&ke_salt, &pw]);
        let derive = |bk: &[u8]| fit_block(hash_alg.digest(&[&h, bk]), 16);
        let enc_vhi = aes_cbc_encrypt(
            &derive(&BLOCK_KEY_VERIFIER_HASH_INPUT),
            &ke_salt,
            &verifier_input,
        );
        let enc_vhv = aes_cbc_encrypt(
            &derive(&BLOCK_KEY_VERIFIER_HASH_VALUE),
            &ke_salt,
            &verifier_hash,
        );
        let enc_kv = aes_cbc_encrypt(&derive(&BLOCK_KEY_ENCRYPTED_KEY), &ke_salt, &pkg_key);

        let xml = format!(
            r#"<encryption>
  <keyData saltSize='16' blockSize='16' keyBits='128' hashSize='32' cipherAlgorithm='AES' cipherChaining='ChainingModeCBC' hashAlgorithm='SHA256' saltValue='{kd}'/>
  <keyEncryptors>
    <keyEncryptor uri='http://schemas.microsoft.com/office/2006/keyEncryptor/certificate'>
      <p:encryptedKey spinCount='0' saltSize='16' blockSize='16' keyBits='128' hashSize='32' cipherAlgorithm='DES' cipherChaining='ChainingModeCBC' hashAlgorithm='SHA256' saltValue='{kd}' encryptedVerifierHashInput='{kd}' encryptedVerifierHashValue='{kd}' encryptedKeyValue='{kd}'/>
    </keyEncryptor>
    <keyEncryptor uri='http://schemas.microsoft.com/office/2006/keyEncryptor/password'>
      <p:encryptedKey spinCount='0' saltSize='16' blockSize='16' keyBits='128' hashSize='32' cipherAlgorithm='AES' cipherChaining='ChainingModeCBC' hashAlgorithm='SHA256' saltValue='{ke}' encryptedVerifierHashInput='{vhi}' encryptedVerifierHashValue='{vhv}' encryptedKeyValue='{kv}'/>
    </keyEncryptor>
  </keyEncryptors>
</encryption>"#,
            kd = BASE64.encode(kd_salt),
            ke = BASE64.encode(ke_salt),
            vhi = BASE64.encode(&enc_vhi),
            vhv = BASE64.encode(&enc_vhv),
            kv = BASE64.encode(&enc_kv),
        );
        let mut info = Vec::new();
        info.extend_from_slice(&4u16.to_le_bytes());
        info.extend_from_slice(&4u16.to_le_bytes());
        info.extend_from_slice(&0x40u32.to_le_bytes());
        info.extend_from_slice(xml.as_bytes());
        let mut pkg = (payload.len() as u64).to_le_bytes().to_vec();
        let pkg_iv = fit_block(hash_alg.digest(&[&kd_salt, &0u32.to_le_bytes()]), 16);
        pkg.extend_from_slice(&aes_cbc_encrypt(&pkg_key, &pkg_iv, payload));
        let cfb = build_cfb(&[("EncryptionInfo", &info), ("EncryptedPackage", &pkg)]);

        let dec = decrypt_ooxml(&cfb, "SingleQuote1!").expect("decrypt ok");
        assert_eq!(dec.as_slice(), payload);
    }

    #[test]
    fn standard_rejects_verifier_hash_size_zero_and_mismatch() {
        let payload = b"PK\x03\x04standard workbook";
        for bad_len in [0u32, 8, 32] {
            let mut header = vec![0u8; 32];
            header[0..4].copy_from_slice(&0x24u32.to_le_bytes());
            header[8..12].copy_from_slice(&0x660eu32.to_le_bytes());
            header[12..16].copy_from_slice(&0x8004u32.to_le_bytes());
            header[16..20].copy_from_slice(&128u32.to_le_bytes());

            let mut info = Vec::new();
            info.extend_from_slice(&3u16.to_le_bytes());
            info.extend_from_slice(&2u16.to_le_bytes());
            info.extend_from_slice(&0x24u32.to_le_bytes());
            info.extend_from_slice(&(header.len() as u32).to_le_bytes());
            info.extend_from_slice(&header);
            info.extend_from_slice(&16u32.to_le_bytes()); // saltSize
            info.extend_from_slice(&[0x33u8; 16]); // salt
            info.extend_from_slice(&[0u8; 16]); // enc_verifier
            info.extend_from_slice(&bad_len.to_le_bytes()); // bad verifierHashSize
            info.extend_from_slice(&[0u8; 32]); // enc_verifier_hash

            let mut pkg = (payload.len() as u64).to_le_bytes().to_vec();
            pkg.extend_from_slice(&[0u8; 32]);
            let cfb = build_cfb(&[("EncryptionInfo", &info), ("EncryptedPackage", &pkg)]);

            let err = decrypt_ooxml(&cfb, "ANY_WRONG_PASSWORD").unwrap_err();
            assert!(
                matches!(err, DecryptError::Corrupt(_)),
                "verifierHashSize={bad_len} should be Corrupt, got {err:?}"
            );
        }
    }

    #[test]
    fn standard_key_size_zero_derives_from_alg_id() {
        let payload = b"PK\x03\x04aes256 default key size";
        let salt = [0x33u8; 16];
        let pw = encode_utf16le("PAN256");
        let key = derive_standard_key(&salt, &pw, 32); // AES-256

        let verifier = [0x77u8; 16];
        let verifier_hash = HashAlg::Sha1.digest(&[&verifier]);
        let mut vh_padded = [0u8; 32];
        vh_padded[..verifier_hash.len()].copy_from_slice(&verifier_hash);
        let enc_verifier = aes_ecb_encrypt(&key, &verifier);
        let enc_verifier_hash = aes_ecb_encrypt(&key, &vh_padded);

        let mut header = vec![0u8; 32];
        header[0..4].copy_from_slice(&0x24u32.to_le_bytes());
        header[8..12].copy_from_slice(&0x6610u32.to_le_bytes()); // AES-256
        header[12..16].copy_from_slice(&0x8004u32.to_le_bytes()); // SHA-1
        header[16..20].copy_from_slice(&0u32.to_le_bytes()); // keySize=0 -> derive 32 bytes

        let mut info = Vec::new();
        info.extend_from_slice(&3u16.to_le_bytes());
        info.extend_from_slice(&2u16.to_le_bytes());
        info.extend_from_slice(&0x24u32.to_le_bytes());
        info.extend_from_slice(&(header.len() as u32).to_le_bytes());
        info.extend_from_slice(&header);
        info.extend_from_slice(&16u32.to_le_bytes());
        info.extend_from_slice(&salt);
        info.extend_from_slice(&enc_verifier);
        info.extend_from_slice(&20u32.to_le_bytes());
        info.extend_from_slice(&enc_verifier_hash);

        let mut pkg = (payload.len() as u64).to_le_bytes().to_vec();
        pkg.extend_from_slice(&aes_ecb_encrypt(&key, payload));
        let cfb = build_cfb(&[("EncryptionInfo", &info), ("EncryptedPackage", &pkg)]);

        let dec = decrypt_ooxml(&cfb, "PAN256").expect("decrypt ok");
        assert_eq!(dec.as_slice(), payload);
    }

    #[test]
    fn cfb_rejects_huge_num_fat_sectors_without_oom() {
        let mut header = vec![0u8; 512];
        header[..8].copy_from_slice(&CFB_SIGNATURE);
        header[30..32].copy_from_slice(&9u16.to_le_bytes()); // 512-byte sectors
        header[32..34].copy_from_slice(&6u16.to_le_bytes()); // 64-byte mini sector
        header[44..48].copy_from_slice(&u32::MAX.to_le_bytes()); // absurd FAT count
        let err = Cfb::parse(&header).err().expect("should fail");
        assert!(matches!(err, DecryptError::Corrupt(_)), "{err:?}");
        assert!(matches!(inspect_cfb(&header), CfbKind::Corrupt(_)));
    }

    #[test]
    fn cfb_rejects_cyclic_difat() {
        let sector_size = 512usize;
        let total_sectors = 112usize;
        let mut data = vec![0u8; (total_sectors + 1) * sector_size];
        data[..8].copy_from_slice(&CFB_SIGNATURE);
        data[30..32].copy_from_slice(&9u16.to_le_bytes()); // 512-byte sectors
        data[32..34].copy_from_slice(&6u16.to_le_bytes()); // 64-byte mini sector
        data[44..48].copy_from_slice(&110u32.to_le_bytes()); // needs DIFAT beyond inline 109
        data[68..72].copy_from_slice(&0u32.to_le_bytes()); // first DIFAT = sector 0
        data[72..76].copy_from_slice(&10u32.to_le_bytes()); // claims 10 DIFAT sectors
        for i in 0..109 {
            data[76 + i * 4..76 + (i + 1) * 4].copy_from_slice(&(i as u32 + 1).to_le_bytes());
        }
        // Sector 0: DIFAT sector whose next-DIFAT pointer loops back to sector 0.
        let sec0 = sector_size;
        for i in 0..127 {
            data[sec0 + i * 4..sec0 + (i + 1) * 4].copy_from_slice(&FREESECT.to_le_bytes());
        }
        data[sec0 + 127 * 4..sec0 + 128 * 4].copy_from_slice(&0u32.to_le_bytes());

        let err = Cfb::parse(&data).err().expect("should detect cycle");
        assert_eq!(
            err,
            DecryptError::Corrupt("DIFAT chain cycle detected".into())
        );
    }
}
