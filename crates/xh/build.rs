use std::{path::Path, process::Command};

fn main() {
    let web = Path::new("../../web");
    for input in [
        "src",
        "public",
        "index.html",
        "vite.config.ts",
        "tsconfig.json",
        "package.json",
        "package-lock.json",
    ] {
        println!("cargo:rerun-if-changed=../../web/{input}");
    }
    let npm = |args: &[&str]| {
        let status = Command::new(if cfg!(windows) { "npm.cmd" } else { "npm" })
            .current_dir(web)
            .args(args)
            .status()
            .expect("install Node.js 22.12+ and npm to build xh Web");
        assert!(status.success(), "npm {args:?} failed");
    };
    let lock = std::fs::read(web.join("package-lock.json")).expect("missing Web lockfile");
    let marker = web.join("node_modules/.xh-lock");
    if std::fs::read(&marker).ok().as_ref() != Some(&lock) {
        npm(&["ci", "--ignore-scripts", "--no-fund", "--no-audit"]);
        std::fs::write(marker, lock).unwrap();
    }
    // Give concurrent Cargo targets independent output directories.
    let output = std::env::var("OUT_DIR").unwrap();
    npm(&["run", "build", "--", "--outDir", &output]);
}
