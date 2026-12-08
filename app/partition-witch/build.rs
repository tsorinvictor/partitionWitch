use embed_manifest::{embed_manifest, manifest::ExecutionLevel, new_manifest};

fn main() {
    let manifest = new_manifest("PartitionWitch").requested_execution_level(ExecutionLevel::RequireAdministrator);
    embed_manifest(manifest).expect("unable to embed the Windows manifest");
    println!("cargo:rerun-if-changed=build.rs");
}
