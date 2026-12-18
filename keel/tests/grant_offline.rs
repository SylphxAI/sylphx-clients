//! Offline grants use a fixed clock and local Ed25519 keys, never a JWKS endpoint.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sylphx_keel::{
    ports::{EntitlementPort, Purchase, Store},
    GrantVerifier, KeySet, VerifyError,
};

const START: i64 = 1_800_000_000;
const END: i64 = START + 300;
const PURCHASE: Purchase<'static> = Purchase {
    user_id: "player",
    store: Store::AppStore,
    product_id: "annual",
    bundle_or_package: "example.game",
};

struct SignerKey {
    kid: &'static str,
    key: SigningKey,
}

impl SignerKey {
    fn jwk(&self) -> Value {
        json!({
            "kty": "OKP", "crv": "Ed25519", "kid": self.kid,
            "x": B64.encode(self.key.verifying_key().as_bytes()),
        })
    }

    fn sign(&self, claims: &Value) -> String {
        let header = json!({"alg":"EdDSA", "typ":"money-grant+jwt", "kid":self.kid});
        let input = format!(
            "{}.{}",
            B64.encode(header.to_string()),
            B64.encode(claims.to_string())
        );
        let signature = self.key.sign(input.as_bytes());
        format!("{input}.{}", B64.encode(signature.to_bytes()))
    }
}

fn current() -> SignerKey {
    SignerKey {
        kid: "current",
        key: SigningKey::from_bytes(&[42; 32]),
    }
}

fn verifier(keys: &[Value]) -> GrantVerifier {
    let keys: KeySet = serde_json::from_value(json!({"keys":keys})).unwrap();
    GrantVerifier::new(keys, "live", vec![PURCHASE.product_id.into()])
}

fn claims() -> Value {
    json!({
        "iss": "https://api.sylphx.com/v1/money", "aud": "sylphx:env:live",
        "iat": START - 120, "nbf": START, "exp": END,
        "sub": PURCHASE.user_id, "product_id": PURCHASE.product_id,
        "bundle_or_package": PURCHASE.bundle_or_package, "platform": "ios",
        "transaction_id": "order-1", "quantity": 1, "environment": "production",
    })
}

#[test]
fn grant_window_is_half_open_with_zero_clock_skew() {
    let signer = current();
    let verifier = verifier(&[signer.jwk()]);
    let token = signer.sign(&claims());
    // iat is already in the past, so only nbf can block early use.
    for now in [START - 61, START - 1, END, END + 1] {
        assert_eq!(
            verifier.verify(&token, PURCHASE, now).err(),
            Some(VerifyError::Expired),
            "now={now}"
        );
    }
    for now in [START, END - 1] {
        verifier.verify(&token, PURCHASE, now).unwrap();
    }
}

#[test]
fn signed_grants_must_match_issuer_and_environment_audience() {
    let signer = current();
    let verifier = verifier(&[signer.jwk()]);
    let other = "https://other.example/v1/money";
    for (field, value, error) in [
        ("iss", other, VerifyError::Issuer(other.into())),
        ("aud", "sylphx:env:staging", VerifyError::Audience),
    ] {
        let mut payload = claims();
        payload[field] = json!(value);
        let token = signer.sign(&payload);
        assert_eq!(verifier.verify(&token, PURCHASE, START).err(), Some(error));
    }
}

#[test]
fn one_bit_change_in_ed25519_signature_fails_closed() {
    let signer = current();
    let verifier = verifier(&[signer.jwk()]);
    let token = signer.sign(&claims());
    verifier.verify(&token, PURCHASE, START).unwrap();
    let (input, signature) = token.rsplit_once('.').unwrap();
    let mut bytes = B64.decode(signature).unwrap();
    bytes[0] ^= 1;
    let tampered = format!("{input}.{}", B64.encode(bytes));
    assert_eq!(
        verifier.verify(&tampered, PURCHASE, START).err(),
        Some(VerifyError::Signature)
    );
}

#[test]
fn removing_a_revoked_signing_key_invalidates_its_unexpired_grants() {
    // Key revocation takes effect on snapshot replacement. Purchase revocation
    // is a separate host policy, not a decision made by GrantVerifier.
    let old = SignerKey {
        kid: "retired",
        key: SigningKey::from_bytes(&[17; 32]),
    };
    let active = current();
    let before = verifier(&[old.jwk(), active.jwk()]);
    let after = verifier(&[active.jwk()]);
    let token = old.sign(&claims());
    before.verify(&token, PURCHASE, START).unwrap();
    assert_eq!(
        after.verify(&token, PURCHASE, START).err(),
        Some(VerifyError::UnknownKey(old.kid.into()))
    );
    after
        .verify(&active.sign(&claims()), PURCHASE, START)
        .unwrap();
}
