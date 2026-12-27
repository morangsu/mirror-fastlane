//! 构建时把扩展 manifest.json 的版本号嵌入 exe（MFL_EXT_VERSION），
//! 自举阶段据此判断浏览器中的扩展是否缺失或过旧。

use std::path::Path;

fn main() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifest.json");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let version = std::fs::read_to_string(&manifest)
        .ok()
        .and_then(|s| {
            let key = "\"version\"";
            let i = s.find(key)?;
            let rest = &s[i + key.len()..];
            let start = rest.find('"')? + 1;
            let tail = &rest[start..];
            let end = tail.find('"')?;
            Some(tail[..end].to_string())
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "0.0.0".into());
    println!("cargo:rustc-env=MFL_EXT_VERSION={}", version);
}
