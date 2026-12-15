use chrono::Utc;
use hmac::{Hmac, Mac};
use reqwest::Client;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::R2Config;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Error)]
pub enum R2Error {
    #[error("R2 request failed (network/transport error)")]
    Transport,
    #[error("R2 returned unexpected HTTP status {0}")]
    HttpStatus(u16),
    #[error("invalid R2 endpoint URL")]
    InvalidEndpoint,
    #[error("failed to parse R2 list response")]
    ParseError,
}

#[derive(Clone)]
pub struct R2Client {
    http: Client,
    cfg: R2Config,
}

impl R2Client {
    pub fn new(cfg: R2Config) -> Result<Self, R2Error> {
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| R2Error::Transport)?;
        Ok(Self { http, cfg })
    }

    pub async fn put_object(&self, key: &str, body: Vec<u8>, content_type: &str) -> Result<(), R2Error> {
        let path = format!("/{}/{}", encode_uri_segment(&self.cfg.bucket), encode_uri_path(key));
        let url = format!("{}{}", self.cfg.endpoint, path);
        let payload_hash = sha256_hex_bytes(&body);

        let signed = self.sign_request("PUT", &path, "", &payload_hash)?;
        let resp = self
            .http
            .put(&url)
            .header("host", &signed.host)
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &payload_hash)
            .header("authorization", &signed.authorization)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .map_err(|_| R2Error::Transport)?;

        if !resp.status().is_success() {
            return Err(R2Error::HttpStatus(resp.status().as_u16()));
        }
        Ok(())
    }

    pub async fn get_object(&self, key: &str) -> Result<Vec<u8>, R2Error> {
        let path = format!("/{}/{}", encode_uri_segment(&self.cfg.bucket), encode_uri_path(key));
        let url = format!("{}{}", self.cfg.endpoint, path);
        let payload_hash = sha256_hex_bytes(&[]);

        let signed = self.sign_request("GET", &path, "", &payload_hash)?;
        let resp = self
            .http
            .get(&url)
            .header("host", &signed.host)
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &payload_hash)
            .header("authorization", &signed.authorization)
            .send()
            .await
            .map_err(|_| R2Error::Transport)?;

        if !resp.status().is_success() {
            return Err(R2Error::HttpStatus(resp.status().as_u16()));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|_| R2Error::Transport)
    }

    pub async fn list_objects_v2(&self, prefix: &str) -> Result<Vec<String>, R2Error> {
        let mut all_keys = Vec::new();
        let mut continuation: Option<String> = None;

        loop {
            let mut params: Vec<(&str, String)> = vec![
                ("list-type", "2".to_string()),
                ("prefix", prefix.to_string()),
            ];
            if let Some(ref token) = continuation {
                params.push(("continuation-token", token.clone()));
            }
            params.sort_by(|a, b| a.0.cmp(b.0));

            let canonical_query = params
                .iter()
                .map(|(k, v)| format!("{}={}", encode_uri_segment(k), encode_uri_segment(v)))
                .collect::<Vec<_>>()
                .join("&");

            let path = format!("/{}", encode_uri_segment(&self.cfg.bucket));
            let url = format!("{}{}?{}", self.cfg.endpoint, path, canonical_query);
            let payload_hash = sha256_hex_bytes(&[]);

            let signed = self.sign_request("GET", &path, &canonical_query, &payload_hash)?;
            let resp = self
                .http
                .get(&url)
                .header("host", &signed.host)
                .header("x-amz-date", &signed.amz_date)
                .header("x-amz-content-sha256", &payload_hash)
                .header("authorization", &signed.authorization)
                .send()
                .await
                .map_err(|_| R2Error::Transport)?;

            if !resp.status().is_success() {
                return Err(R2Error::HttpStatus(resp.status().as_u16()));
            }
            let xml = resp.text().await.map_err(|_| R2Error::Transport)?;
            let (keys, next_token) = parse_list_v2_xml(&xml)?;
            all_keys.extend(keys);

            match next_token {
                Some(tok) if !tok.is_empty() => continuation = Some(tok),
                _ => break,
            }
        }

        Ok(all_keys)
    }

    fn sign_request(
        &self,
        method: &str,
        canonical_uri: &str,
        canonical_query: &str,
        payload_hash: &str,
    ) -> Result<SignedHeaders, R2Error> {
        let host = extract_host(&self.cfg.endpoint)?;
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();

        let canonical_headers = format!(
            "host:{}\nx-amz-content-sha256:{}\nx-amz-date:{}\n",
            host, payload_hash, amz_date
        );
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";

        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            method, canonical_uri, canonical_query, canonical_headers, signed_headers, payload_hash
        );

        let credential_scope = format!("{}/{}/s3/aws4_request", date_stamp, self.cfg.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            amz_date,
            credential_scope,
            sha256_hex_bytes(canonical_request.as_bytes())
        );

        let k_date = hmac_sha256(
            format!("AWS4{}", self.cfg.secret_access_key).as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, self.cfg.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            self.cfg.access_key_id, credential_scope, signed_headers, signature
        );

        Ok(SignedHeaders {
            host,
            amz_date,
            authorization,
        })
    }
}

struct SignedHeaders {
    host: String,
    amz_date: String,
    authorization: String,
}

fn extract_host(endpoint: &str) -> Result<String, R2Error> {
    let without_scheme = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))
        .ok_or(R2Error::InvalidEndpoint)?;
    let host = without_scheme
        .split('/')
        .next()
        .filter(|h| !h.is_empty())
        .ok_or(R2Error::InvalidEndpoint)?;
    Ok(host.to_string())
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn encode_uri_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn encode_uri_path(key: &str) -> String {
    key.split('/')
        .map(encode_uri_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn parse_list_v2_xml(xml: &str) -> Result<(Vec<String>, Option<String>), R2Error> {
    let mut keys = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Key>") {
        let after_start = &rest[start + 5..];
        let end = after_start.find("</Key>").ok_or(R2Error::ParseError)?;
        let raw_key = &after_start[..end];
        keys.push(unescape_xml(raw_key));
        rest = &after_start[end + 6..];
    }

    let next_token = if let Some(start) = xml.find("<NextContinuationToken>") {
        let after = &xml[start + 23..];
        let end = after
            .find("</NextContinuationToken>")
            .ok_or(R2Error::ParseError)?;
        Some(unescape_xml(&after[..end]))
    } else {
        None
    };

    Ok((keys, next_token))
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}
