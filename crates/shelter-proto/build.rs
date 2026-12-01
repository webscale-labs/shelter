fn main() -> Result<(), Box<dyn std::error::Error>> {
    let protos = [
        "proto/shelter/v1/objects.proto",
        "proto/shelter/v1/api.proto",
        "proto/shelter/v1/storage.proto",
    ];
    for proto in protos {
        println!("cargo:rerun-if-changed={proto}");
    }
    // protox is a pure-Rust protobuf compiler, so building doesn't need `protoc`.
    let file_descriptors = protox::compile(protos, ["proto"])?;
    // The server renders responses as JSON for browsers from this descriptor set.
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(
        out_dir.join("file_descriptor_set.bin"),
        prost::Message::encode_to_vec(&file_descriptors),
    )?;
    prost_build::Config::new()
        .bytes(["."])
        .enable_type_names()
        .compile_fds(file_descriptors)?;
    Ok(())
}
