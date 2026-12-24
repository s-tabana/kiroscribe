//! 製品の結合テストで、任意の配布物に使い捨ての鍵で署名する見本。
use aws_lc_rs::signature::{KeyPair as _, PqdsaKeyPair, ML_DSA_65_SIGNING};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use semver::Version;
use serde_json::{json, Value};
use update_trust::Policy;

fn mldsa65(key: &PqdsaKeyPair, product: &str, version: &str, artifact: &[u8]) -> Value {
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA512, artifact);
    let sha512: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let size = artifact.len();
    let statement = format!(
        "update-statement/1\nproduct={product}\nchannel=stable\nversion={version}\nbuild=0\nos=windows\narch=x86_64\nkind=nsis\nsize={size}\nsha512={sha512}\n"
    );
    let mut signature = vec![0; ML_DSA_65_SIGNING.signature_len()];
    key.sign(statement.as_bytes(), &mut signature).unwrap();
    json!({ "statement": STANDARD.encode(statement), "signatures": [STANDARD.encode(signature)] })
}

// [UPD-034]
#[test]
fn sign_and_verify() {
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
    let policy = Policy {
        product: "example",
        os: "windows",
        arch: "x86_64",
        kind: "nsis",
        max_size: update_trust::MAX_ARTIFACT_BYTES,
        public_keys: vec![key.public_key().as_ref().to_vec()],
    };
    let signed = mldsa65(&key, "example", "1.2.3", b"installer");
    let statement = policy
        .verify(Some(&signed), "1.2.3", &Version::new(1, 2, 2))
        .unwrap();
    assert_eq!(statement.check_artifact(b"installer"), Ok(()));
}
