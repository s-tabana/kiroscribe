fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        // `windows_session` のテストが ComCtl32 v6 の関数（`SetWindowSubclass` 等）をリンクするため、
        // テスト実行ファイルへ共通コントロール v6 のマニフェストを埋め込む。
        let manifest_dir = std::path::PathBuf::from(
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"),
        );
        let manifest = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("ワークスペースのルートを特定できません")
            .join("src-tauri")
            .join("windows-app-manifest.xml");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-tests=/MANIFESTINPUT:{}", manifest.display());
        println!("cargo:rustc-link-arg-tests=/MANIFESTUAC:NO");
    }
}
