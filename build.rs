fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir.join("proto");

    println!("cargo:rerun-if-changed=proto/proxy.proto");
    println!("cargo:rerun-if-changed=build.rs");

    let file_descriptors = protox::compile(
        &["proxy.proto"],
        &[proto_dir.to_str().unwrap()],
    )?;

    // Proxy is a gRPC client — only generate client stubs.
    tonic_prost_build::configure()
        .build_client(true)
        .build_server(false)
        .compile_fds(file_descriptors)?;

    Ok(())
}
