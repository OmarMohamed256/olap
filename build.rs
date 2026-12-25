// Sets cfg(has_data) when the SF0.1 PAX file exists, so tests that read it are reported as
// ignored (with the reason) instead of failing on a fresh clone.
fn main() {
    let path = "data/sf0.1/lineitem.pax";
    println!("cargo::rerun-if-changed={path}");
    println!("cargo::rustc-check-cfg=cfg(has_data)");
    if std::path::Path::new(path).exists() {
        println!("cargo::rustc-cfg=has_data");
    }
}
