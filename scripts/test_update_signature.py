#!/usr/bin/env python3
"""update_signature.py のテスト。鍵は使い捨てで、python3 と openssl 3.5 以上だけを使う。"""
import base64
import hashlib
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest

import make_test_vectors as vectors
import update_signature as us

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "update_signature.py")
ARTIFACT = b"installer bytes"


def minisign(*fields):
    text = "untrusted comment: x\nAAAA\ntrusted comment: " + "\t".join(fields) + "\nAAAA\n"
    return us.b64(text.encode())


class Case(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = directory.name
        self.key = vectors.new_key()
        self.artifact = self.write("artifact", ARTIFACT)
        self.public_key = self.write("mldsa65.pub", us.b64(vectors.public_key(self.key)).encode() + b"\r\n")

    def write(self, name, data):
        path = os.path.join(self.directory, name)
        with open(path, "wb") as f:
            f.write(data)
        return path

    def run_script(self, *args, stdin="", env=None):
        return subprocess.run([sys.executable, SCRIPT, *args], input=stdin, capture_output=True, text=True, env=env)

    def options(self, target, version):
        build = ["--build", "7"] if target == "android-apk" else []
        return ["--product", "example", "--target", target, "--version", version, *build,
                "--artifact", self.artifact, "--public-key", self.public_key]

    def signed(self, target, version="1.2.3", key=None, extra=()):
        output = os.path.join(self.directory, "mldsa65.json")
        result = self.run_script("sign", *self.options(target, version), *extra, "--output", output,
                                 stdin=us.b64(key or self.key) + "\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        with open(output, encoding="ascii") as f:
            return json.load(f)

    def manifest(self, target, version="1.2.3", extra=()):
        mldsa65 = self.signed(target, version, extra=extra)
        if target == "android-apk":
            return {"versionName": version, "versionCode": 7, "apkUrl": "https://example.com/a.apk", "size": len(ARTIFACT),
                    "sha256": hashlib.sha256(ARTIFACT).hexdigest(), "mldsa65": mldsa65}
        platform = {"signature": minisign("timestamp:1", "file:a.exe", f"version:{version}"), "url": "https://example.com/a.exe"}
        return {"version": version, "notes": "", "platforms": {"windows-x86_64": platform}, "mldsa65": mldsa65}

    def check(self, target, manifest, version="1.2.3", extra=()):
        raw = manifest if isinstance(manifest, bytes) else json.dumps(manifest).encode()
        return self.run_script("check", *self.options(target, version), *extra, "--manifest", self.write("latest.json", raw))

    def refuse(self, target, change, reason):
        manifest = self.manifest(target)
        result = self.check(target, change(manifest) or manifest)
        self.assertEqual(result.returncode, 1, reason)
        self.assertIn(reason, result.stderr)

    def test_accepts_what_it_signed(self):
        for target in us.TARGETS:
            result = self.check(target, self.manifest(target))
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_prerelease_only_when_allowed(self):
        allow = ["--allow-prerelease"]
        manifest = self.manifest("windows-nsis", "1.2.3-beta.1", allow)
        self.assertEqual(self.check("windows-nsis", manifest, "1.2.3-beta.1", allow).returncode, 0)
        self.assertIn("プレリリースの版に署名しない", self.check("windows-nsis", manifest, "1.2.3-beta.1").stderr)

    def test_versions(self):
        for good in ["0.0.0", "999999999.0.1", "1.0.0-0", "1.0.0-0a.-.b", "1.0.0-" + "a" * 58]:
            us.make_statement("p", "windows-nsis", good, 0, ARTIFACT, True)
        for bad in ["1.0", "1.0.0.0", "v1.0.0", "01.0.0", "1.0.1000000000", "1.0.0-", "1.0.0-01", "1.0.0-a..b", "1.0.0+a", "1.0.0-a+b",
                    "1.0.0-" + "a" * 59, "1.0.0\n", "1.0.0-é", "１.0.0"]:
            with self.assertRaises(us.Refused, msg=bad):
                us.make_statement("p", "windows-nsis", bad, 0, ARTIFACT, True)

    def test_inputs_the_app_would_refuse(self):
        for product, target, build, artifact in [
                ("P", "windows-nsis", 0, ARTIFACT), ("p", "windows-nsis", 1, ARTIFACT), ("p", "android-apk", 0, ARTIFACT),
                ("p", "android-apk", 2**31, ARTIFACT), ("p", "windows-nsis", 0, b""),
                ("p", "windows-nsis", 0, bytes(us.MAX_ARTIFACT_BYTES + 1))]:
            with self.assertRaises(us.Refused):
                us.make_statement(product, target, "1.2.3", build, artifact)

    def test_refuses_wrong_keys(self):
        other = us.b64(vectors.new_key())
        for stdin, reason in [(other, "公開鍵で合格しない"), ("", "base64"), ("abcd", "種だけの PKCS#8")]:
            result = self.run_script("sign", *self.options("windows-nsis", "1.2.3"), "--output", self.directory + "/x", stdin=stdin)
            self.assertEqual(result.returncode, 1)
            self.assertIn(reason, result.stderr)
            self.assertFalse(os.path.exists(self.directory + "/x"))

    def test_private_key_stays_out_of_arguments_and_files(self):
        log, temporary = os.path.join(self.directory, "log"), os.path.join(self.directory, "tmp")
        os.mkdir(temporary)
        real = subprocess.run(["sh", "-c", "command -v openssl"], capture_output=True, text=True).stdout.strip()
        fake = self.write("openssl", f'#!/bin/sh\necho "$@" >> {log}\ncat {temporary}/*/* >> {log}\nexec {real} "$@"\n'.encode())
        os.chmod(fake, stat.S_IRWXU)
        env = {**os.environ, "PATH": f"{self.directory}:{os.environ['PATH']}", "TMPDIR": temporary}
        result = self.run_script("sign", *self.options("windows-nsis", "1.2.3"), "--output", self.directory + "/out",
                                 stdin=us.b64(self.key), env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        with open(log, "rb") as f:
            seen = f.read() + (result.stdout + result.stderr).encode()
        self.assertIn(b"-sign", seen)
        self.assertIn(b"update-statement/1", seen)
        for form in [self.key[22:], us.b64(self.key).encode(), self.key[22:].hex().encode()]:
            self.assertNotIn(form, seen)
        self.assertEqual(os.listdir(temporary), [])

    def test_manifest_size_limit(self):
        manifest = self.manifest("windows-nsis")
        room = us.MAX_MANIFEST_BYTES - len(json.dumps(manifest).encode())
        self.assertEqual(self.check("windows-nsis", {**manifest, "notes": "x" * room}).returncode, 0)
        self.assertIn("256 KiB", self.check("windows-nsis", {**manifest, "notes": "x" * (room + 1)}).stderr)

    def test_refuses_desktop_manifest(self):
        def platform(**change):
            return lambda m: m["platforms"]["windows-x86_64"].update(change)

        for change, reason in [
                (lambda m: b"{", "そろっていない"),
                (lambda m: m.pop("mldsa65"), "そろっていない"),
                (lambda m: m.update(platforms={}), "そろっていない"),
                (lambda m: m.update(version="1.2.4"), "配布物と違う"),
                (lambda m: m.update(version="v1.2.3"), "配布物と違う"),
                (platform(url="http://example.com/a.exe"), "https ではない"),
                (platform(signature=minisign("file:a.exe")), "1つだけではない"),
                (platform(signature=minisign("version:1.2.4")), "1つだけではない"),
                (platform(signature=minisign("version:1.2.3", "version:1.2.3")), "1つだけではない"),
                (platform(signature="!"), "base64"),
                (platform(signature=us.b64(b"x")), "minisign"),
                (lambda m: m["mldsa65"].update(statement=us.b64(b"x")), "記述が"),
                (lambda m: m["mldsa65"].update(signatures=[]), "1つではない"),
                (lambda m: m["mldsa65"].update(signatures=m["mldsa65"]["signatures"] * 2), "1つではない"),
                (lambda m: m["mldsa65"].update(signatures=[us.b64(b"x")]), "長さ")]:
            with self.subTest(reason=reason):
                self.refuse("windows-nsis", change, reason)

    def test_refuses_android_manifest(self):
        for change in [{"versionName": "1.2.4"}, {"versionCode": 8}, {"versionCode": "7"}, {"versionCode": 7.0},
                       {"size": 1}, {"sha256": "0" * 64}, {"apkUrl": "http://example.com/a.apk"}]:
            with self.subTest(change=change):
                self.refuse("android-apk", lambda m, c=change: m.update(c), "違う" if "apkUrl" not in change else "https")

    def test_refuses_changed_signature_and_artifact(self):
        def flip(m):
            signature = base64.b64decode(m["mldsa65"]["signatures"][0])
            m["mldsa65"]["signatures"] = [us.b64(vectors.flip(signature, 100))]

        self.refuse("windows-nsis", flip, "公開鍵で合格しない")
        manifest = self.manifest("windows-nsis")
        self.write("artifact", ARTIFACT + b"x")
        self.assertIn("記述が", self.check("windows-nsis", manifest).stderr)


if __name__ == "__main__":
    unittest.main()
