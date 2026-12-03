//! The webhook checks every driver's `events` facet shares.

use hmac::{Hmac, KeyInit, Mac};
use moatless_ports::source_control::{WebhookRejection, WebhookRequest};
use sha2::Sha256;

/// Check that `signature_hex` is `HMAC-SHA256(secret, body)`, in constant
/// time; a malformed digest is a mismatch too, and so is an empty `secret`,
/// whose signature anyone can compute.
pub fn verify_hmac_sha256(
    secret: &str,
    body: &[u8],
    signature_hex: &str,
) -> Result<(), WebhookRejection> {
    if secret.is_empty() {
        return Err(WebhookRejection::BadSignature);
    }
    let expected = hex::decode(signature_hex).map_err(|_| WebhookRejection::BadSignature)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|_| WebhookRejection::BadSignature)?;
    mac.update(body);
    mac.verify_slice(&expected)
        .map_err(|_| WebhookRejection::BadSignature)
}

/// The value of `name` on `request`, or the rejection naming it.
pub fn required_header<'a>(
    request: &'a WebhookRequest,
    name: &'static str,
) -> Result<&'a str, WebhookRejection> {
    request
        .header(name)
        .ok_or(WebhookRejection::MissingHeader(name))
}

/// `request`'s body as JSON.
pub fn json_body(request: &WebhookRequest) -> Result<serde_json::Value, WebhookRejection> {
    serde_json::from_slice(&request.body).map_err(|e| WebhookRejection::InvalidJson(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn only_the_secrets_own_digest_verifies() {
        let signature = sign("s3cret", b"{}");
        assert_eq!(verify_hmac_sha256("s3cret", b"{}", &signature), Ok(()));
        assert_eq!(
            verify_hmac_sha256("other", b"{}", &signature),
            Err(WebhookRejection::BadSignature)
        );
        assert_eq!(
            verify_hmac_sha256("s3cret", b"{ }", &signature),
            Err(WebhookRejection::BadSignature)
        );
        assert_eq!(
            verify_hmac_sha256("s3cret", b"{}", "not-hex"),
            Err(WebhookRejection::BadSignature)
        );
    }

    #[test]
    fn an_empty_secret_verifies_nothing_even_its_own_digest() {
        assert_eq!(
            verify_hmac_sha256("", b"{}", &sign("", b"{}")),
            Err(WebhookRejection::BadSignature)
        );
    }
}
