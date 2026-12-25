//! RFC 9449 DPoP (ES256 / P-256 raw R||S) proof signing and verification for Google OAuth.
use anyhow::{Context, Result, anyhow, ensure};
use aws_lc_rs::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
use serde_json::{Map, Value, json};

pub(crate) struct DpopKeyPair {
    pair: EcdsaKeyPair,
}

impl DpopKeyPair {
    /// Generates a fresh P-256 DPoP key pair and returns `(pair, base64url(pkcs8_der))`.
    pub(crate) fn generate() -> Result<(Self, String)> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow!("cannot generate P-256 DPoP key pair"))?;
        let encoded = BASE64_URL_SAFE_NO_PAD.encode(pkcs8.as_ref());
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref())
            .map_err(|_| anyhow!("cannot load generated P-256 DPoP key pair"))?;
        Ok((Self { pair }, encoded))
    }

    pub(crate) fn from_pkcs8_b64(encoded: &str) -> Result<Self> {
        let bytes = BASE64_URL_SAFE_NO_PAD
            .decode(encoded.trim().as_bytes())
            .context("invalid DPoP key encoding")?;
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &bytes)
            .map_err(|_| anyhow!("invalid P-256 DPoP private key"))?;
        Ok(Self { pair })
    }

    pub(crate) fn public_xy(&self) -> Result<(String, String)> {
        let pub_bytes = self.pair.public_key().as_ref();
        ensure!(
            pub_bytes.len() == 65 && pub_bytes[0] == 0x04,
            "unexpected P-256 public key representation"
        );
        let x = BASE64_URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let y = BASE64_URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        Ok((x, y))
    }

    /// Produces a compact RFC 9449 `dpop+jwt` proof signed with ES256 raw 64-byte `R || S`.
    pub(crate) fn sign_proof(
        &self,
        htm: &str,
        htu: &str,
        jti: &str,
        iat: i64,
        nonce: Option<&str>,
    ) -> Result<String> {
        let (x, y) = self.public_xy()?;
        let header = json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": {
                "kty": "EC",
                "crv": "P-256",
                "x": x,
                "y": y,
            }
        });
        let mut payload = Map::new();
        payload.insert("jti".into(), Value::String(jti.to_owned()));
        payload.insert("htm".into(), Value::String(htm.to_owned()));
        payload.insert("htu".into(), Value::String(htu.to_owned()));
        payload.insert("iat".into(), Value::Number(iat.into()));
        if let Some(nonce) = nonce.filter(|s| !s.is_empty()) {
            payload.insert("nonce".into(), Value::String(nonce.to_owned()));
        }

        let header_b64 = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?);
        let payload_b64 = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
        let signing_input = format!("{header_b64}.{payload_b64}");

        let rng = SystemRandom::new();
        let sig = self
            .pair
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| anyhow!("cannot sign DPoP proof"))?;
        ensure!(
            sig.as_ref().len() == 64,
            "ES256 DPoP signature must be 64 raw R||S bytes"
        );
        let sig_b64 = BASE64_URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("{signing_input}.{sig_b64}"))
    }
}

/// Verifies a compact `dpop+jwt` proof and returns its decoded payload claims.
#[cfg(test)]
pub(crate) fn verify_proof(proof: &str, expected_htm: &str, expected_htu: &str) -> Result<Value> {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    let parts: Vec<&str> = proof.split('.').collect();
    ensure!(parts.len() == 3, "invalid DPoP JWT structure");
    let header_bytes = BASE64_URL_SAFE_NO_PAD.decode(parts[0].as_bytes())?;
    let payload_bytes = BASE64_URL_SAFE_NO_PAD.decode(parts[1].as_bytes())?;
    let sig_bytes = BASE64_URL_SAFE_NO_PAD.decode(parts[2].as_bytes())?;
    ensure!(
        sig_bytes.len() == 64,
        "expected 64-byte raw R||S ES256 signature, got {}",
        sig_bytes.len()
    );

    let header: Value = serde_json::from_slice(&header_bytes)?;
    ensure!(header["typ"] == "dpop+jwt", "invalid DPoP typ");
    ensure!(header["alg"] == "ES256", "invalid DPoP alg");
    let jwk = &header["jwk"];
    ensure!(
        jwk["kty"] == "EC" && jwk["crv"] == "P-256",
        "invalid DPoP jwk"
    );
    let x = BASE64_URL_SAFE_NO_PAD.decode(jwk["x"].as_str().context("missing x")?.as_bytes())?;
    let y = BASE64_URL_SAFE_NO_PAD.decode(jwk["y"].as_str().context("missing y")?.as_bytes())?;
    ensure!(
        x.len() == 32 && y.len() == 32,
        "invalid P-256 coordinate length"
    );

    let mut uncompressed = Vec::with_capacity(65);
    uncompressed.push(0x04);
    uncompressed.extend_from_slice(&x);
    uncompressed.extend_from_slice(&y);

    let signing_input = format!("{}.{}", parts[0], parts[1]);
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &uncompressed)
        .verify(signing_input.as_bytes(), &sig_bytes)
        .map_err(|_| anyhow!("DPoP ES256 signature verification failed"))?;

    let payload: Value = serde_json::from_slice(&payload_bytes)?;
    ensure!(payload["htm"] == expected_htm, "DPoP htm mismatch");
    ensure!(payload["htu"] == expected_htu, "DPoP htu mismatch");
    Ok(payload)
}

/// Parses an RFC 7231 IMF-fixdate header (e.g. `Sun, 06 Nov 1994 08:49:37 GMT`) into Unix seconds.
pub(crate) fn parse_http_date_unix(raw: &str) -> Option<i64> {
    let parts: Vec<&str> = raw.trim().split_ascii_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month: i64 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let time_parts: Vec<&str> = parts[4].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: i64 = time_parts[0].parse().ok()?;
    let min: i64 = time_parts[1].parse().ok()?;
    let sec: i64 = time_parts[2].parse().ok()?;
    if !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
        || year < 1970
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpop_es256_proof_signs_raw_64_byte_signature_and_verifies() {
        let (key, pkcs8) = DpopKeyPair::generate().unwrap();
        let reloaded = DpopKeyPair::from_pkcs8_b64(&pkcs8).unwrap();
        let proof = reloaded
            .sign_proof(
                "POST",
                "https://oauth2.googleapis.com/token",
                "jti-test-1",
                1_750_000_000,
                Some("nonce-abc"),
            )
            .unwrap();
        let claims = verify_proof(&proof, "POST", "https://oauth2.googleapis.com/token").unwrap();
        assert_eq!(claims["jti"], "jti-test-1");
        assert_eq!(claims["iat"], 1_750_000_000);
        assert_eq!(claims["nonce"], "nonce-abc");
        assert_eq!(key.public_xy().unwrap(), reloaded.public_xy().unwrap());
    }

    #[test]
    fn parses_imf_fixdate_header() {
        assert_eq!(
            parse_http_date_unix("Thu, 01 Jan 1970 00:00:00 GMT"),
            Some(0)
        );
        assert_eq!(
            parse_http_date_unix("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date_unix("not-a-date"), None);
    }
}
