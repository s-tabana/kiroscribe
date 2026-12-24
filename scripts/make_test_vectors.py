#!/usr/bin/env python3
"""アプリの検証のコードの試験ベクトルを作る: make_test_vectors.py <書き出し先>

鍵は、実行のたびに作って捨てる。署名は、公開で使う update_signature.py の sign で付ける。
CI では毎回作り直し、Rust か Kotlin のテストに TEST_VECTORS で渡す。
"""
import base64
import collections
import hashlib
import json
import os
import subprocess
import sys

from update_signature import MAX_ARTIFACT_BYTES, PRIVATE_PREFIX, TARGETS, make_statement, sign

DESKTOP, ANDROID = "example-desktop", "example-android"
ARTIFACT = b"test artifact bytes\n"
PRODUCTS = {DESKTOP: ("windows-nsis", "0.0.8", 0), ANDROID: ("android-apk", "0.1.500", 500)}
NOW = {DESKTOP: {"version": "0.0.7", "build": 0}, ANDROID: {"version": "0.1.499", "build": 499}}


def new_key():
    return PRIVATE_PREFIX + os.urandom(32)


def public_key(private_key):
    command = ["openssl", "pkey", "-inform", "DER", "-pubout", "-outform", "DER"]
    return subprocess.run(command, input=private_key, capture_output=True, check=True).stdout[-1952:]


def b64(data):
    return base64.b64encode(data).decode("ascii")


def flip(data, i):
    return data[:i] + bytes([data[i] ^ 1]) + data[i + 1:]


def build():
    first, second, unknown, other = (new_key() for _ in range(4))
    base = {p: make_statement(p, target, version, number, ARTIFACT) for p, (target, version, number) in PRODUCTS.items()}
    cases = []

    def raw(name, product, mldsa65, expect, announced=None, current=None, mode="update"):
        _, version, number = PRODUCTS[product]
        cases.append({
            "name": name, "product": product, "mode": mode, "current": {**NOW[product], **(current or {})},
            "announced": {"version": version, "build": number, **(announced or {})}, "mldsa65": mldsa65, "expect": expect,
        })

    def add(name, product, statement, signatures, expect, **extra):
        text = [s if isinstance(s, str) else b64(s) for s in [statement, *signatures]]
        raw(name, product, {"statement": text[0], "signatures": text[1:]}, expect, **extra)

    def variant(name, product, change, expect, **extra):
        """値を変えた記述に、正しい鍵で署名する。"""
        lines = base[product].decode().splitlines()
        lines = [f"{k}={change[k]}" if (k := line.split("=")[0]) in change else line for line in lines]
        message = ("\n".join(lines) + "\n").encode()
        add(name, product, message, [sign(message, first)], expect, **extra)

    def broken(name, message):
        add(name, DESKTOP, message, [sign(message, first)], "format")

    d, st = DESKTOP, base[DESKTOP]
    sg, text = sign(st, first), b64(sign(st, first))

    # 合格する場合
    variant("valid-desktop", d, {}, "signature")
    variant("valid-android", ANDROID, {}, "ok")
    for name, version in [("prerelease", "0.0.8-beta.1"), ("version-64-characters", "0.0.8-" + "a" * 58)]:
        variant(f"valid-{name}", d, {"version": version}, "ok", announced={"version": version})
    add("valid-second-key", d, st, [sign(st, second)], "ok")
    add("valid-second-of-two-signatures", d, st, [sign(st, unknown), sg], "ok")
    add("valid-third-of-three-signatures", d, st, [sign(st, unknown), sign(st, other), sg], "ok")
    raw("valid-unknown-fields-ignored", d, {"required": False, "keys": [b64(st)], "statement": b64(st), "signatures": [text]}, "ok")

    # mldsa65 の欠落と型
    raw("missing", d, None, "envelope")
    raw("not-an-object", d, "not required", "envelope")
    raw("required-false-only", d, {"required": False}, "envelope")
    raw("wrong-types", d, {"statement": 1, "signatures": {}}, "envelope")
    raw("signature-not-a-string", d, {"statement": b64(st), "signatures": [1]}, "envelope")

    # 署名
    add("untrusted-key", d, st, [sign(st, unknown)], "signature")
    add("no-signatures", d, st, [], "envelope")
    add("too-many-signatures", d, st, [sg] * 4, "envelope")
    add("nonempty-context", d, st, [sign(st, first, ["-pkeyopt", "context-string:other-use"])], "signature")
    add("statement-one-byte", d, flip(st, 40), [sg], "signature")
    for i in (0, 47, 48, 1500, 3247, 3308):
        add(f"signature-one-byte-{i}", d, st, [flip(sg, i)], "signature")
    add("signature-3308-bytes", d, st, [sg[:-1]], "envelope")
    add("signature-3310-bytes", d, st, [sg + b"\0"], "envelope")
    add("valid-and-short-signature", d, st, [sg, sg[:-1]], "envelope")
    add("signature-empty", d, st, [""], "envelope")
    add("signature-base64-newline", d, st, [f"{text[:76]}\n{text[76:]}"], "envelope")
    add("signature-base64-space", d, st, [f" {text}"], "envelope")
    add("signature-base64-broken", d, st, [f"!{text[1:]}"], "envelope")
    add("signature-base64-extra-padding", d, st, [f"{text}="], "envelope")
    add("statement-base64-no-padding", d, b64(st).rstrip("=") if b64(st).endswith("=") else b64(st)[:-1], [sg], "envelope")
    add("statement-empty", d, "", [sg], "envelope")
    long = st.ljust(1025, b"x")
    add("statement-1025-bytes", d, long, [sign(long, first)], "envelope")

    # 製品、チャネル、OS
    variant("other-product", d, {"product": "example-other"}, "product")
    variant("other-channel", d, {"channel": "beta"}, "channel")
    variant("other-os", d, {"os": "android"}, "target")
    variant("other-arch", d, {"arch": "aarch64"}, "target")
    variant("other-kind", d, {"kind": "apk"}, "target")
    variant("other-product-android", ANDROID, {"product": "example-other"}, "product")
    variant("other-os-android", ANDROID, {"os": "windows"}, "target")

    # 版とビルド番号
    variant("version-differs-from-announced", d, {"version": "0.0.9"}, "version-mismatch")
    for name, version in [("prerelease", "0.0.8-rc.1"), ("with-v", "v0.0.8"), ("build-metadata", "0.0.8+win")]:
        variant(f"announced-{name}", d, {}, "version-mismatch", announced={"version": version})
    variant("prerelease-differs-from-announced", d, {"version": "0.0.8-rc.1"}, "version-mismatch")
    variant("build-differs-from-announced", d, {"build": 1}, "version-mismatch")
    variant("build-differs-from-announced-android", ANDROID, {"build": 501}, "version-mismatch")
    variant("version-differs-from-announced-android", ANDROID, {"version": "0.1.501"}, "version-mismatch")
    variant("same-version", d, {"version": "0.0.7"}, "not-newer", announced={"version": "0.0.7"})
    variant("older-version", d, {"version": "0.0.6"}, "not-newer", announced={"version": "0.0.6"})
    variant("same-build-android", ANDROID, {"version": "0.1.499", "build": 499}, "not-newer", announced=NOW[ANDROID])
    old = {"version": "0.1.498", "build": 498}
    variant("older-build-android", ANDROID, old, "not-newer", announced=old)
    variant("numeric-compare", d, {"version": "0.0.10"}, "ok", current={"version": "0.0.9"}, announced={"version": "0.0.10"})
    variant("numeric-compare-older", d, {"version": "0.3.0"}, "not-newer", current={"version": "0.11.3"}, announced={"version": "0.3.0"})
    big = "999999999.999999999.999999999"
    variant("largest-version", d, {"version": big}, "ok", announced={"version": big})
    variant("current-is-prerelease-of-same-version", d, {}, "ok", current={"version": "0.0.8-rc.1"})
    variant("current-is-newer-prerelease", d, {}, "not-newer", current={"version": "0.0.9-rc.1"})

    # 大きさ
    variant("size-at-limit", d, {"size": MAX_ARTIFACT_BYTES}, "ok")
    variant("size-over-limit", d, {"size": MAX_ARTIFACT_BYTES + 1}, "size")
    variant("size-over-limit-android", ANDROID, {"size": MAX_ARTIFACT_BYTES + 1}, "size")

    # 記述の形式
    upper = hashlib.sha512(ARTIFACT).hexdigest().upper().encode()
    broken("format-version-2", st.replace(b"update-statement/1", b"update-statement/2"))
    broken("extra-line", st + b"note=x\n")
    broken("extra-final-newline", st + b"\n")
    broken("missing-final-newline", st[:-1])
    broken("crlf", st.replace(b"\n", b"\r\n"))
    broken("missing-line", st.replace(b"channel=stable\n", b""))
    broken("swapped-lines", st.replace(b"os=windows\narch=x86_64\n", b"arch=x86_64\nos=windows\n"))
    broken("duplicate-line", st.replace(b"os=windows\n", b"os=windows\nos=windows\n"))
    for name, version in [("leading-zero", b"0.0.08"), ("prerelease-leading-zero", b"0.0.8-01"),
                          ("prerelease-empty", b"0.0.8-"), ("prerelease-empty-label", b"0.0.8-a..b"), ("65-characters", b"0.0.8-" + b"a" * 59),
                          ("build-metadata", b"0.0.8+abc"), ("prerelease-build-metadata", b"0.0.8-a+b"),
                          ("part-10-digits", b"0.0.1000000000"), ("two-parts", b"0.8")]:
        broken(f"version-{name}", st.replace(b"version=0.0.8", b"version=" + version))
    broken("size-zero-and-other-product", st.replace(b"example-desktop", b"example-other").replace(b"size=20", b"size=0"))
    broken("size-leading-zero", st.replace(b"size=", b"size=0"))
    broken("size-plus-sign", st.replace(b"size=", b"size=+"))
    broken("hash-uppercase", st.replace(upper.lower(), upper))
    broken("space-after-equals", st.replace(b"os=windows", b"os= windows"))
    broken("tab", st.replace(b"os=windows", b"os=windows\t"))
    broken("nul", st.replace(b"os=windows", b"os=windows\0"))
    broken("non-ascii", st.replace(b"os=windows", b"os=window\xe9"))

    # 今と同じ版の自己確認
    same = {"announced": NOW[d], "mode": "inspect"}
    variant("inspect-same-version", d, {"version": "0.0.7"}, "ok", **same)
    variant("inspect-same-build-android", ANDROID, NOW[ANDROID], "ok", announced=NOW[ANDROID], mode="inspect")
    current = st.replace(b"version=0.0.8", b"version=0.0.7")
    add("inspect-untrusted-key", d, current, [sign(current, unknown)], "signature", **same)
    raw("inspect-missing", d, None, "envelope", **same)
    variant("inspect-other-version", d, {}, "version-mismatch", **same)

    assert len({c["name"] for c in cases}) == len(cases)
    counts = collections.Counter(c["product"] for c in cases)
    return {
        "note": "使い捨ての試験用の鍵で作った。製品の鍵ではない",
        "trustedKeys": [b64(public_key(k)) for k in (first, second)],
        "artifact": b64(ARTIFACT), "maxSize": MAX_ARTIFACT_BYTES,
        "targets": {p: dict(zip(("os", "arch", "kind"), TARGETS[target])) for p, (target, _, _) in PRODUCTS.items()},
        "counts": {"total": len(cases), **counts}, "cases": cases,
    }


if __name__ == "__main__":
    vectors = build()
    with open(sys.argv[1], "w", encoding="utf-8", newline="\n") as f:
        json.dump(vectors, f, ensure_ascii=False, indent=1)
        f.write("\n")
    print("試験ベクトル", vectors["counts"])
