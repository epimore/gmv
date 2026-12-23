use std::io;
use std::path::PathBuf;

fn main() -> io::Result<()> {
    let manifest_dir =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let proto_root = manifest_dir.join("proto");
    let protos = [
        proto_root.join("common/v1/types.proto"),
        proto_root.join("guard/v1/node_control.proto"),
        proto_root.join("guard/v1/control.proto"),
        proto_root.join("session/v1/control.proto"),
        proto_root.join("session/onvif/v1/catalog.proto"),
        proto_root.join("session/onvif/v1/live.proto"),
        proto_root.join("stream/v1/control.proto"),
        proto_root.join("stream/v1/analysis.proto"),
        proto_root.join("avai/v1/control.proto"),
        proto_root.join("avai/model_management/v1/management.proto"),
        proto_root.join("avai/feedback/v1/feedback.proto"),
        proto_root.join("avai/external_provider/v1/provider.proto"),
        proto_root.join("center_agent/v1/control.proto"),
        proto_root.join("component_management/v1/management.proto"),
    ];

    println!("cargo:rerun-if-changed=build.rs");
    for proto in &protos {
        println!("cargo:rerun-if-changed={}", proto.display());
    }
    for entry in proto_root.read_dir()? {
        let entry = entry?;
        if entry.path().is_dir() {
            println!("cargo:rerun-if-changed={}", entry.path().display());
        }
    }

    let protoc = protoc_bin_vendored::protoc_bin_path().map_err(vendored_error)?;
    let vendored_include = protoc_bin_vendored::include_path().map_err(vendored_error)?;
    let descriptor_path = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set"))
        .join("gmv_protocol_descriptor.bin");

    let mut prost = tonic_prost_build::Config::new();
    prost.protoc_executable(protoc);
    prost.bytes([
        ".gmv.stream.v1.VideoSample.payload",
        ".gmv.stream.v1.EncodedVideoSample.parameter_sets",
    ]);

    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .file_descriptor_set_path(descriptor_path)
        .compile_with_config(prost, &protos, &[proto_root, vendored_include])
}

fn vendored_error(error: protoc_bin_vendored::Error) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, error)
}
