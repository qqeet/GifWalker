use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    for p in ["app.rc", "app.manifest", "Assets/app.ico"] {
        println!("cargo:rerun-if-changed={p}");
    }
    println!("cargo:rerun-if-env-changed=RC");
    let rc = env::var_os("RC")
        .map(PathBuf::from)
        .or_else(|| {
            let root = PathBuf::from(env::var_os("ProgramFiles(x86)")?).join("Windows Kits/10/bin");
            fs::read_dir(root)
                .ok()?
                .flatten()
                .map(|d| d.path().join("x64/rc.exe"))
                .filter(|p| p.exists())
                .max()
        })
        .unwrap_or_else(|| PathBuf::from("rc.exe"));
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let out = out_dir.join("app.res");
    let mut cmd = Command::new(rc);
    cmd.arg("/nologo").arg("/fo").arg(&out).arg("app.rc");
    let ok = cmd
        .status()
        .expect("Windows SDK resource compiler required");
    assert!(ok.success(), "Windows resource compiler failed");
    println!("cargo:rustc-link-arg-bin=GifWalker=/MANIFEST:NO");
    println!("cargo:rustc-link-arg-bin=GifWalker={}", out.display());
}
