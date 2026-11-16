fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    neuro_buildinfo::emit();
}
