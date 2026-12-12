fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 未显式指定 PROTOC 时，回退到 vendored 的 protoc 二进制，避免依赖系统安装。
    if std::env::var_os("PROTOC").is_none() {
        std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?);
    }
    // Keep the descriptor with Cargo's generated files. Windows build launchers
    // can expose an unwritable system temp directory to the build script.
    let descriptor =
        std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("vnt-descriptor.bin");
    prost_build::Config::new()
        .enum_attribute(
            ".vnt.EncoderMode",
            "#[derive(serde::Serialize, serde::Deserialize)] #[serde(rename_all = \"lowercase\")]",
        )
        .file_descriptor_set_path(descriptor)
        .compile_protos(&["proto/vnt.proto"], &["proto"])?;
    Ok(())
}
