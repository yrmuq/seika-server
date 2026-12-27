use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use chrono::Utc;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rand::rngs::OsRng;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::fs;

use crate::config::StorageMode;
use crate::errors::{ApiError, ApiResult};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct Storage {
    mode: StorageMode,
    cipher_key: [u8; 32],
    http: Client,
}

impl Storage {
    pub fn new(mode: StorageMode, cipher_key: [u8; 32]) -> Self {
        Self {
            mode,
            cipher_key,
            http: Client::new(),
        }
    }

    pub async fn ensure_ready(&self) -> ApiResult<()> {
        if let StorageMode::Local { root } = &self.mode {
            fs::create_dir_all(root)
                .await
                .map_err(|e| ApiError::storage_error(format!("Cannot create storage dir: {e}")))?;
        }
        Ok(())
    }

    pub fn encrypt_blob(&self, plaintext: &[u8]) -> ApiResult<Vec<u8>> {
        self.encrypt_owned(plaintext.to_vec())
    }

    fn encrypt_owned(&self, mut plaintext: Vec<u8>) -> ApiResult<Vec<u8>> {
        let cipher = Aes256Gcm::new_from_slice(&self.cipher_key)
            .map_err(|_| ApiError::storage_error("Invalid storage cipher key"))?;
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let n = plaintext.len();
        plaintext.resize(n + 28, 0);
        plaintext.copy_within(..n, 12);
        plaintext[..12].copy_from_slice(&nonce_bytes);
        let tag = cipher
            .encrypt_in_place_detached(nonce, b"", &mut plaintext[12..12 + n])
            .map_err(|_| ApiError::storage_error("Failed to encrypt blob"))?;
        plaintext[12 + n..].copy_from_slice(&tag);
        Ok(plaintext)
    }

    pub fn decrypt_blob(&self, payload: &[u8]) -> ApiResult<Vec<u8>> {
        if payload.len() < 12 {
            return Err(ApiError::storage_error("Corrupted encrypted payload"));
        }
        let cipher = Aes256Gcm::new_from_slice(&self.cipher_key)
            .map_err(|_| ApiError::storage_error("Invalid storage cipher key"))?;
        let nonce = Nonce::from_slice(&payload[..12]);
        cipher
            .decrypt(nonce, &payload[12..])
            .map_err(|_| ApiError::storage_error("Failed to decrypt blob"))
    }

    pub async fn put(&self, key: &str, plaintext: &[u8]) -> ApiResult<()> {
        validate_key(key)?;
        self.write_encrypted(key, self.encrypt_blob(plaintext)?)
            .await
    }

    pub async fn put_owned(&self, key: &str, plaintext: Vec<u8>) -> ApiResult<()> {
        validate_key(key)?;
        let this = self.clone();
        let data = tokio::task::spawn_blocking(move || this.encrypt_owned(plaintext))
            .await
            .map_err(|_| ApiError::storage_error("Storage worker stopped"))??;
        self.write_encrypted(key, data).await
    }

    async fn write_encrypted(&self, key: &str, encrypted: Vec<u8>) -> ApiResult<()> {
        match &self.mode {
            StorageMode::Local { root } => {
                let path = local_path(root, key)?;
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .await
                        .map_err(|e| ApiError::storage_error(format!("mkdir failed: {e}")))?;
                }
                fs::write(&path, &encrypted)
                    .await
                    .map_err(|e| ApiError::storage_error(format!("write failed: {e}")))?;
                Ok(())
            }
            StorageMode::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => {
                self.s3_request(
                    "PUT",
                    endpoint,
                    bucket,
                    region,
                    access_key,
                    secret_key,
                    key,
                    Some(encrypted),
                )
                .await?;
                Ok(())
            }
        }
    }

    pub async fn get(&self, key: &str) -> ApiResult<Vec<u8>> {
        validate_key(key)?;
        let encrypted = match &self.mode {
            StorageMode::Local { root } => {
                let path = local_path(root, key)?;
                fs::read(&path)
                    .await
                    .map_err(|_| ApiError::not_found("Stored object not found"))?
            }
            StorageMode::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => {
                self.s3_request(
                    "GET", endpoint, bucket, region, access_key, secret_key, key, None,
                )
                .await?
            }
        };
        self.decrypt_blob(&encrypted)
    }

    pub async fn delete(&self, key: &str) -> ApiResult<()> {
        validate_key(key)?;
        match &self.mode {
            StorageMode::Local { root } => {
                let path = local_path(root, key)?;
                if let Err(e) = fs::remove_file(&path).await
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(ApiError::storage_error(format!("Delete failed: {e}")));
                }
                Ok(())
            }
            StorageMode::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => {
                self.s3_request(
                    "DELETE", endpoint, bucket, region, access_key, secret_key, key, None,
                )
                .await?;
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn s3_request(
        &self,
        method: &str,
        endpoint: &str,
        bucket: &str,
        region: &str,
        access_key: &str,
        secret_key: &str,
        key: &str,
        body: Option<Vec<u8>>,
    ) -> ApiResult<Vec<u8>> {
        let base = endpoint.trim_end_matches('/');
        let uri_path = format!("/{bucket}/{key}");
        let full_url = format!("{base}{uri_path}");
        let parsed = url::Url::parse(&full_url)
            .map_err(|_| ApiError::storage_error("Invalid S3 endpoint URL"))?;
        let host = match parsed.port() {
            Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or_default()),
            None => parsed.host_str().unwrap_or_default().to_string(),
        };

        let payload = body.unwrap_or_default();
        let payload_hash = hex::encode(Sha256::digest(&payload));
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();

        let canonical_headers =
            format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical_request = format!(
            "{method}\n{uri_path}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
            hex::encode(Sha256::digest(canonical_request.as_bytes()))
        );

        let k_date = hmac_sha256(
            format!("AWS4{secret_key}").as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
        );

        let req_method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| ApiError::storage_error("Invalid HTTP method"))?;
        let resp = self
            .http
            .request(req_method, &full_url)
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", &payload_hash)
            .header("Authorization", authorization)
            .body(payload)
            .send()
            .await
            .map_err(|e| ApiError::storage_error(format!("S3 request failed: {e}")))?;

        if method == "DELETE" && resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() {
            return Err(ApiError::storage_error(format!(
                "S3 returned status {}",
                resp.status()
            )));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| ApiError::storage_error(format!("S3 body read failed: {e}")))
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn validate_key(key: &str) -> ApiResult<()> {
    if key.is_empty() || key.starts_with('/') || key.contains("..") || key.contains('\\') {
        return Err(ApiError::storage_error("Invalid storage key"));
    }
    Ok(())
}

fn local_path(root: &Path, key: &str) -> ApiResult<PathBuf> {
    validate_key(key)?;
    Ok(root.join(key))
}
