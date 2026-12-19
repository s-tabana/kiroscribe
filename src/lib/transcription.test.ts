import { describe, expect, it } from "vitest";
import { CUSTOM_URL_MAX_LEN, customBaseUrlOrigin, normalizeCustomBaseUrl } from "./transcription";

describe("transcription URL の検証と正規化", () => {
  it("[SET-021][SEC-005] 有効な接続先 URL を正規化し、オリジンを取り出せる", () => {
    // Rust 側（crates/core/src/settings.rs の custom_base_url_validation_and_normalization）と同じ入力と期待値
    const validCases: ReadonlyArray<readonly [string, string, string]> = [
      ["https://api.example.com/v1", "https://api.example.com/v1", "https://api.example.com"],
      ["https://api.example.com/v1/", "https://api.example.com/v1", "https://api.example.com"],
      ["https://api.example.com/v1///", "https://api.example.com/v1", "https://api.example.com"],
      [" https://API.Example.com:443/v1/ ", "https://api.example.com/v1", "https://api.example.com"],
      ["https://api.example.com:8443/v1/", "https://api.example.com:8443/v1", "https://api.example.com:8443"],
      ["https://api.example.com/", "https://api.example.com", "https://api.example.com"],
      [
        "https://api.example.com/v1/audio/transcriptions",
        "https://api.example.com/v1",
        "https://api.example.com",
      ],
      [
        "https://api.example.com/v1/audio/transcriptions/",
        "https://api.example.com/v1",
        "https://api.example.com",
      ],
      [
        "https://api.example.com/audio/transcriptions",
        "https://api.example.com",
        "https://api.example.com",
      ],
    ];

    for (const [input, expected, origin] of validCases) {
      expect(normalizeCustomBaseUrl(input), input).toBe(expected);
      expect(customBaseUrlOrigin(input), input).toBe(origin);
    }
  });

  it("[SET-021][SEC-005] 不正な接続先 URL を拒否する", () => {
    const tooLong = `https://api.example.com/${"a".repeat(CUSTOM_URL_MAX_LEN)}`;
    // Rust 側（crates/core/src/settings.rs の custom_base_url_validation_and_normalization）と同じ入力一覧
    const invalidCases = [
      "",
      "   ",
      "http://api.example.com/v1",
      "http://127.0.0.1:8080/v1",
      "file:///etc/passwd",
      "ftp://api.example.com/v1",
      "api.example.com/v1",
      "https://",
      "https:///v1",
      "https://user@api.example.com/v1",
      "https://user:pass@api.example.com/v1",
      "https://@api.example.com/v1",
      "https://api.example.com/v1?key=1",
      "https://api.example.com/v1?",
      "https://api.example.com/v1#frag",
      "https://api.example.com/v1#",
      "https://api.example.com/v1 path",
      "https://api.example.com/v1\u0007",
      "https://evil.example\\@good.example/v1",
      tooLong,
    ];

    for (const input of invalidCases) {
      expect(normalizeCustomBaseUrl(input), JSON.stringify(input)).toBeNull();
      expect(customBaseUrlOrigin(input), JSON.stringify(input)).toBeNull();
    }
  });
});
