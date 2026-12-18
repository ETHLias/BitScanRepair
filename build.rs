// Release version from the VERSION file ("VYYYY-MM-DD-NN"), and on Windows the
// icon, version info and manifest embedded into the .exe files.
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=VERSION");
    println!("cargo:rerun-if-changed=packaging/windows");
    let raw = std::fs::read_to_string("VERSION").expect("read VERSION");
    let ver = raw.trim();
    let nums = parse(ver).unwrap_or_else(|| panic!("VERSION must look like V2026-12-17-01, found {ver:?}"));
    println!("cargo:rustc-env=BSR_VERSION={ver}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let dir = std::env::current_dir().unwrap().join("packaging/windows");
        let p = |f: &str| dir.join(f).display().to_string().replace('\\', "/");
        let tpl = std::fs::read_to_string(dir.join("bitscanrepair.rc")).expect("read bitscanrepair.rc");
        let rc = tpl
            .replace("@ICON@", &p("bitscanrepair.ico"))
            .replace("@MANIFEST@", &p("bitscanrepair.manifest"))
            .replace("@VERNUM@", &format!("{},{},{},{}", nums[0], nums[1], nums[2], nums[3]))
            .replace("@VERSION@", ver);
        let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("bitscanrepair.rc");
        std::fs::write(&out, rc).unwrap();
        embed_resource::compile(&out, embed_resource::NONE).manifest_optional().expect("embed Windows resources");
    }
}

/// "V2026-12-17-01" -> [2026, 12, 17, 1]
fn parse(v: &str) -> Option<[u16; 4]> {
    let rest = v.strip_prefix('V')?;
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() != 4 || [4, 2, 2, 2] != [parts[0].len(), parts[1].len(), parts[2].len(), parts[3].len()] {
        return None;
    }
    let n: Vec<u16> = parts.iter().map(|s| s.parse().ok()).collect::<Option<_>>()?;
    ((1..=12).contains(&n[1]) && (1..=31).contains(&n[2]) && n[3] >= 1).then(|| [n[0], n[1], n[2], n[3]])
}
