fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    let mut config = prost_build::Config::new();
    config.boxed(".entmoot.v1.ServerAuthResponse.result.ok");
    config.compile_protos(&["proto/entmoot.proto"], &["proto"])?;
    Ok(())
}
