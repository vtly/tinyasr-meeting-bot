// Сборка: если в каталоге моделей (models/ или $TELEMOST_MODELS_DIR) лежат распакованные модели
// TinyASR (en-ru-uk.tzf, silero_vad.onnx, tinypar.tpar, tinylid.bin), они встраиваются прямо в
// исполняемый файл — получается один переносимый exe без внешних файлов.
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/capture-init.js");
    println!("cargo:rustc-check-cfg=cfg(embedded_models)");

    let dir = std::env::var("TELEMOST_MODELS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("models"));
    println!("cargo:rerun-if-env-changed=TELEMOST_MODELS_DIR");

    let files = [
        ("ASR_TZF", "en-ru-uk.tzf"),
        ("VAD_ONNX", "silero_vad.onnx"),
        ("TINYPAR", "tinypar.tpar"),
        ("TINYLID", "tinylid.bin"),
    ];
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let mut code = String::new();
    let mut all = true;
    for (const_name, file_name) in files {
        let path = dir.join(file_name);
        println!("cargo:rerun-if-changed={}", path.display());
        if path.is_file() {
            let abs = std::fs::canonicalize(&path).unwrap_or(path);
            let lit = format!("{:?}", abs.to_string_lossy());
            code.push_str(&format!(
                "pub static {const_name}: &[u8] = include_bytes!({lit});\n"
            ));
        } else {
            all = false;
        }
    }
    if all {
        std::fs::write(out_dir.join("embedded_models.rs"), code).expect("write embedded_models.rs");
        println!("cargo:rustc-cfg=embedded_models");
    } else {
        println!(
            "cargo:warning=Модели TinyASR не найдены в {} — сборка без встроенных моделей. Запустите: python scripts/fetch_models.py",
            dir.display()
        );
    }
}
