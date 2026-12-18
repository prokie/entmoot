fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_WIRE");
    if std::env::var_os("CARGO_FEATURE_WIRE").is_some() {
        let mut config = prost_build::Config::new();
        config.boxed(".entmoot.v1.ServerAuthResponse.result.ok");
        config.compile_protos(&["proto/entmoot.proto"], &["proto"])?;
    }
    Ok(())
}
