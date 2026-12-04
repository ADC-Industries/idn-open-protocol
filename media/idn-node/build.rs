//! The `odbc` feature off Windows: where libodbc is, when it isn't the system's.
fn main() {
    println!("cargo:rerun-if-env-changed=IDN_ODBC_LIB");
    if let Ok(dir) = std::env::var("IDN_ODBC_LIB") {
        println!("cargo:rustc-link-search=native={dir}");
    }
}
