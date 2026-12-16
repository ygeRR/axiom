fn main() {
    println!("cargo:rerun-if-changed=../axiom-ui/dist");
    println!("cargo:rerun-if-changed=../../langs");
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=assets/fonts");
}
