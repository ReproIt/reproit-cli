//! An extension module does not link libpython: the interpreter that loads it
//! has the symbols. The linker of macOS must be told so.
fn main() {
    pyo3_build_config::add_extension_module_link_args();
}
