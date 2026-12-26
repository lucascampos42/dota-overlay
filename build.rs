fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.rc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Ok(out_dir) = std::env::var("OUT_DIR") else { return };
    let obj = format!("{out_dir}/icon.res.o");
    for tool in ["x86_64-w64-mingw32-windres", "windres"] {
        if std::process::Command::new(tool)
            .args(["assets/icon.rc", "-O", "coff", "-o", &obj])
            .status()
            .is_ok_and(|s| s.success())
        {
            println!("cargo:rustc-link-arg-bins={obj}");
            break;
        }
    }
}
