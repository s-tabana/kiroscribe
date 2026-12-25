#!/usr/bin/env python3
"""更新の配布物に ML-DSA-65 の追加の署名を付け、公開する latest.json を調べる。

  update_signature.py sign  <条件> --output mldsa65.json < 秘密鍵
  update_signature.py check <条件> --manifest latest.json

<条件>  --product example-app --target windows-nsis --version 1.2.3 --artifact <配布物> --public-key <mldsa65.pub>
        Android は --target android-apk と --build <versionCode> を指定する。
        プレリリースを配る製品だけ、--allow-prerelease を付ける。

sign は、latest.json の項目 mldsa65 の中身を書き出す。
check は、送る latest.json のバイト列そのものと、配布物を照合する。
秘密鍵（種だけの PKCS#8 を base64 にした1行）は標準入力から読み、引数にもファイルにも書かない。
使うのは、python3 の標準ライブラリと openssl 3.5 以上だけである。
"""
import argparse
import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile

MAX_MANIFEST_BYTES = 256 * 1024
MAX_ARTIFACT_BYTES = 200 * 1024 * 1024
MAX_VERSION_LENGTH = 64
SIGNATURE_BYTES = 3309
TARGETS = {"windows-nsis": ("windows", "x86_64", "nsis"), "android-apk": ("android", "any", "apk")}
# ML-DSA-65 の公開鍵（1952 バイト）と、種だけの秘密鍵（32 バイト）の、DER の決まった先頭。
PUBLIC_PREFIX = bytes.fromhex("308207b2300b0609608648016503040312038207a100")
PRIVATE_PREFIX = bytes.fromhex("3034020100300b060960864801650304031204228020")
NUMBER = r"(?:0|[1-9][0-9]{0,8})"
LABEL = r"(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
VERSION = re.compile(rf"{NUMBER}\.{NUMBER}\.{NUMBER}(?:-{LABEL}(?:\.{LABEL})*)?")


class Refused(Exception):
    """公開してはいけない理由。"""


def b64(data):
    return base64.b64encode(data).decode("ascii")


def unb64(text, what):
    """改行や余分な文字を含まない base64 だけを読む。"""
    try:
        data = base64.b64decode(text, validate=True)
    except (TypeError, ValueError):
        data = b""
    if not data or b64(data) != text:
        raise Refused(f"{what}を base64 として読めない")
    return data


def make_statement(product, target, version, build, artifact, allow_prerelease=False):
    """署名の対象の 10 行を作る。アプリが断る値では作らない。"""
    os_name, arch, kind = TARGETS[target]
    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,31}", product):
        raise Refused("製品の名前が正しくない")
    if not VERSION.fullmatch(version) or len(version) > MAX_VERSION_LENGTH:
        raise Refused("版が x.y.z か x.y.z-<プレリリース>（64 文字まで）ではない")
    if "-" in version and not allow_prerelease:
        raise Refused("この製品では、プレリリースの版に署名しない")
    if not (1 <= build <= 2**31 - 1 if kind == "apk" else build == 0):
        raise Refused("ビルド番号が正しくない（デスクトップは 0、Android は versionCode）")
    if not 1 <= len(artifact) <= MAX_ARTIFACT_BYTES:
        raise Refused("配布物の大きさが 1 バイトから 200 MiB までではない")
    fields = {
        "product": product, "channel": "stable", "version": version, "build": build, "os": os_name, "arch": arch,
        "kind": kind, "size": len(artifact), "sha512": hashlib.sha512(artifact).hexdigest(),
    }
    return ("update-statement/1\n" + "".join(f"{k}={v}\n" for k, v in fields.items())).encode("ascii")


def openssl(directory, files, args, stdin=None):
    """files を directory に書いてから openssl を動かす。args の {名前} は、そのファイルのパスになる。"""
    for name, data in files.items():
        with open(os.path.join(directory, name), "wb") as f:
            f.write(data)
    command = ["openssl"] + [a.format(**{n: os.path.join(directory, n) for n in files}) for a in args]
    return subprocess.run(command, input=stdin, capture_output=True)


def sign(message, private_key, options=()):
    """private_key は種だけの PKCS#8（DER）。"""
    if len(private_key) != 54 or not private_key.startswith(PRIVATE_PREFIX):
        raise Refused("秘密鍵が ML-DSA-65 の種だけの PKCS#8 ではない")
    files, key, stdin = {"message": message}, "/dev/stdin", private_key
    if not os.path.exists(key):  # Windows。動かすのは、使い捨ての鍵を使うテストだけである。
        files["key"], key, stdin = private_key, "{key}", None
    with tempfile.TemporaryDirectory() as directory:
        result = openssl(directory, files, ["pkeyutl", "-sign", "-rawin", "-in", "{message}",
                                            "-keyform", "DER", "-inkey", key, *options], stdin)
    if result.returncode != 0 or len(result.stdout) != SIGNATURE_BYTES:
        raise Refused("署名できない（openssl 3.5 以上が要る）: " + result.stderr.decode(errors="replace").strip())
    return result.stdout


def verify(message, signature, public_key):
    with tempfile.TemporaryDirectory() as directory:
        files = {"message": message, "signature": signature, "key": PUBLIC_PREFIX + public_key}
        result = openssl(directory, files, ["pkeyutl", "-verify", "-rawin", "-in", "{message}", "-sigfile",
                                            "{signature}", "-pubin", "-keyform", "DER", "-inkey", "{key}"])
    if result.returncode != 0:
        raise Refused("追加の署名が、リポジトリの公開鍵で合格しない: " + result.stderr.decode(errors="replace").strip())


def read_public_key(path):
    with open(path, encoding="ascii") as f:
        key = unb64(f.read().rstrip(), "公開鍵")
    if len(key) != 1952:
        raise Refused("公開鍵が ML-DSA-65 の長さではない")
    return key


def signed_versions(signature):
    """既存の署名（minisign）の、署名されたコメントにある版をすべて返す。"""
    lines = unb64(signature, "既存の署名").decode("utf-8").splitlines()
    if len(lines) < 4 or not lines[2].startswith("trusted comment: "):
        raise Refused("既存の署名が minisign の形式ではない")
    fields = lines[2].removeprefix("trusted comment: ").split("\t")
    return [f.removeprefix("version:") for f in fields if f.startswith("version:")]


def check_manifest(raw, statement, public_key, target, version, build, artifact):
    """送る latest.json のバイト列が、配布物と一致し、アプリに受け取られる内容か。"""
    if len(raw) > MAX_MANIFEST_BYTES:
        raise Refused("latest.json が 256 KiB を超える")
    try:
        manifest = json.loads(raw)
        added = manifest["mldsa65"]
        signatures = added["signatures"]
        if target == "windows-nsis":
            platform = manifest["platforms"]["windows-x86_64"]
            url, versions = platform["url"], signed_versions(platform["signature"].strip())
            seen, want = [manifest["version"]], [version]
        else:
            url, versions = manifest["apkUrl"], [version]
            seen = [manifest["versionName"], manifest["versionCode"], manifest["size"], manifest["sha256"]]
            want = [version, build, len(artifact), hashlib.sha256(artifact).hexdigest()]
    except (AttributeError, KeyError, TypeError, ValueError) as e:
        raise Refused(f"latest.json に、アプリが読む項目がそろっていない: {type(e).__name__}") from None
    # 1 と 1.0 と True は等しいため、型も比べる。
    if [(type(v), v) for v in seen] != [(type(v), v) for v in want]:
        raise Refused("latest.json の版、大きさ、SHA-256 のどれかが、配布物と違う")
    if not isinstance(url, str) or not url.startswith("https://"):
        raise Refused("latest.json の配布物の URL が https ではない")
    if versions != [version]:
        raise Refused(f"既存の署名の中の版が、{version} の1つだけではない")
    if added.get("statement") != b64(statement):
        raise Refused("latest.json の記述が、配布物から作り直したものと違う")
    if not isinstance(signatures, list) or len(signatures) != 1:
        raise Refused("追加の署名が1つではない")
    signature = unb64(signatures[0], "追加の署名")
    if len(signature) != SIGNATURE_BYTES:
        raise Refused("追加の署名の長さが違う")
    verify(statement, signature, public_key)


def read(path):
    with open(path, "rb") as f:
        return f.read()


def main(argv):
    parser = argparse.ArgumentParser(description="更新の配布物の追加の署名（ML-DSA-65）")
    commands = parser.add_subparsers(dest="command", required=True)
    for name, own in [("sign", "--output"), ("check", "--manifest")]:
        command = commands.add_parser(name)
        for option in ["--product", "--version", "--artifact", "--public-key", own]:
            command.add_argument(option, required=True)
        command.add_argument("--target", required=True, choices=TARGETS)
        command.add_argument("--build", type=int, default=0)
        command.add_argument("--allow-prerelease", action="store_true")
    a = parser.parse_args(argv)
    try:
        artifact, public_key = read(a.artifact), read_public_key(a.public_key)
        statement = make_statement(a.product, a.target, a.version, a.build, artifact, a.allow_prerelease)
        if a.command == "check":
            check_manifest(read(a.manifest), statement, public_key, a.target, a.version, a.build, artifact)
            print(f"公開する latest.json を確かめた: {a.product} {a.version}")
            return 0
        signature = sign(statement, unb64(sys.stdin.read().strip(), "秘密鍵"))
        verify(statement, signature, public_key)
        with open(a.output, "w", encoding="ascii") as f:
            json.dump({"statement": b64(statement), "signatures": [b64(signature)]}, f)
        print(f"追加の署名を付けた: {a.product} {a.version}")
        return 0
    except (Refused, OSError) as e:
        print(f"エラー: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
