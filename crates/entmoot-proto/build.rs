fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/entmoot.proto");
    prost_build::Config::new().compile_protos(&["proto/entmoot.proto"], &["proto"])?;
    Ok(())
}
