//! 共通の試験ベクトルのうち、デスクトップの全件を調べる。
//! 環境変数 `TEST_VECTORS` があれば、その場で作った試験ベクトルを使う。
use base64::{engine::general_purpose::STANDARD, Engine as _};
use semver::Version;
use serde_json::Value;
use update_trust::{public_key, Policy, Refusal};

fn code(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Envelope => "envelope",
        Refusal::Signature => "signature",
        Refusal::Format => "format",
        Refusal::Product => "product",
        Refusal::Channel => "channel",
        Refusal::Target => "target",
        Refusal::VersionMismatch => "version-mismatch",
        Refusal::NotNewer => "not-newer",
        Refusal::Size => "size",
        Refusal::Artifact => "artifact",
    }
}

fn evaluate(policy: &Policy, case: &Value, artifact: &[u8]) -> &'static str {
    let version = |key: &str| case[key]["version"].as_str().unwrap();
    let current = Version::parse(version("current")).unwrap();
    let mldsa65 = Some(&case["mldsa65"]);
    if case["mode"] == "inspect" {
        return policy
            .inspect(mldsa65, &current)
            .map_or_else(code, |()| "ok");
    }
    match policy.verify(mldsa65, version("announced"), &current) {
        Err(refusal) => code(refusal),
        Ok(statement) => {
            if !case["name"].as_str().unwrap().starts_with("size-") {
                let mut changed = artifact.to_vec();
                changed[3] ^= 1;
                assert_eq!(statement.check_artifact(artifact), Ok(()));
                for wrong in [&changed[..], &artifact[1..]] {
                    assert_eq!(statement.check_artifact(wrong), Err(Refusal::Artifact));
                }
            }
            "ok"
        }
    }
}

// [UPD-034][UPD-035][UPD-038]
#[test]
fn shared_vectors() {
    let text = std::env::var("TEST_VECTORS").map_or_else(
        |_| include_str!("test-vectors.json").to_owned(),
        |path| std::fs::read_to_string(path).unwrap(),
    );
    let vectors: Value = serde_json::from_str(&text).unwrap();
    let artifact = STANDARD
        .decode(vectors["artifact"].as_str().unwrap())
        .unwrap();
    let keys = vectors["trustedKeys"].as_array().unwrap();
    let mut policy = Policy {
        product: "example-desktop",
        os: "windows",
        arch: "x86_64",
        kind: "nsis",
        max_size: vectors["maxSize"].as_u64().unwrap(),
        public_keys: keys
            .iter()
            .map(|key| public_key(key.as_str().unwrap()).unwrap())
            .collect(),
    };
    let mut checked = 0;
    let mut wrong = Vec::new();
    for case in vectors["cases"].as_array().unwrap() {
        if case["product"] != policy.product {
            continue;
        }
        checked += 1;
        let got = evaluate(&policy, case, &artifact);
        if got != case["expect"] {
            wrong.push(format!(
                "{}: 期待 {}、結果 {got}",
                case["name"], case["expect"]
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(checked, vectors["counts"][policy.product].as_u64().unwrap());
    println!("合格 {checked} 件");

    let valid = &vectors["cases"][0]["mldsa65"];
    let current = Version::new(0, 0, 7);
    let mut verify = |mldsa65, keys: usize| {
        policy.public_keys.truncate(keys);
        policy.verify(mldsa65, "0.0.8", &current).map(|_| ())
    };
    assert_eq!(verify(Some(valid), 1), Ok(()));
    assert_eq!(verify(None, 1), Err(Refusal::Envelope));
    assert_eq!(verify(Some(valid), 0), Err(Refusal::Signature));
}

// [UPD-034][UPD-035][UPD-038]
#[test]
fn public_key_file() {
    let line = STANDARD.encode([7; 1952]);
    for end in ["", "\n", "\r\n"] {
        assert_eq!(public_key(&format!("{line}{end}")), Some(vec![7; 1952]));
    }
    for bad in [
        String::new(),
        format!(" {line}"),
        STANDARD.encode([7; 1951]),
    ] {
        assert_eq!(public_key(&bad), None);
    }
}
