use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-changed=migrations");
    viewing_orders();
}

/// List the files of `viewing-orders/`, so that adding one needs no other edit.
fn viewing_orders() {
    println!("cargo:rerun-if-changed=viewing-orders");
    let root = env::var("CARGO_MANIFEST_DIR").expect("cargo sets the manifest directory");
    let mut files: Vec<_> = fs::read_dir(Path::new(&root).join("viewing-orders"))
        .expect("viewing-orders/ is part of the source")
        .map(|entry| entry.expect("readable viewing-orders/").path())
        .filter(|path| path.extension().is_some_and(|e| e == "yaml" || e == "yml"))
        .collect();
    files.sort();
    let mut list = String::from("const OWN: &[(&str, &str)] = &[\n");
    for file in files {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .expect("a UTF-8 name");
        // The text itself: a path would outlive the checkout it was built from.
        let text = fs::read_to_string(&file).expect("a readable viewing order");
        list += &format!("    ({name:?}, {text:?}),\n");
    }
    list += "];\n";
    let out = env::var("OUT_DIR").expect("cargo sets the output directory");
    fs::write(Path::new(&out).join("viewing_orders.rs"), list).expect("writable output directory");
}
