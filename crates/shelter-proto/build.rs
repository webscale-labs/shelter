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
    prost_build::Config::new()
        .bytes(["."])
        .compile_fds(file_descriptors)?;
    Ok(())
}
