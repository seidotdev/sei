//! A database is known by the text that made it, and Git may check that text out with other line
//! endings. So the migrations are compiled from a copy that is the same everywhere.

use std::{env, fs, path::Path};

fn main() {
    println!("cargo::rerun-if-changed=migrations");
    let out = env::var_os("OUT_DIR").unwrap();
    for entry in fs::read_dir("migrations").unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|kind| kind == "sql") {
            let sql = fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
            fs::write(Path::new(&out).join(path.file_name().unwrap()), sql).unwrap();
        }
    }
}
