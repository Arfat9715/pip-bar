//! Gives the program its icon, its manifest and what Explorer says about it.

// Binary assets are stored base64-encoded (.b64) in the repo; decode if missing.
fn ensure_asset(path: &str) {
    if std::path::Path::new(path).exists() { return; }
    let b64 = format!("{path}.b64");
    if let Ok(text) = std::fs::read_to_string(&b64) {
        let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        let mut out = Vec::new(); let mut buf = 0u32; let mut bits = 0;
        for c in clean { if c == b'=' { break; }
            let v = match c { b'A'..=b'Z' => c-b'A', b'a'..=b'z' => c-b'a'+26, b'0'..=b'9' => c-b'0'+52, b'+' => 62, b'/' => 63, _ => continue } as u32;
            buf = (buf<<6)|v; bits+=6; if bits>=8 { bits-=8; out.push((buf>>bits) as u8); } }
        let _ = std::fs::write(path, out);
    }
}

fn main() {
    ensure_asset("res/smooth.ico");
    ensure_asset("res/pipbar-logo-64.bgra");
    println!("cargo:rerun-if-changed=res");
    let mut r = winresource::WindowsResource::new();
    r.set_icon("res/smooth.ico")
        .set_manifest_file("res/smooth.manifest")
        .set("ProductName", "PIP BAR")
        .set("FileDescription", "PIP BAR")
        .set("CompanyName", "PIP BAR contributors (fork of Smooth)")
        .set("OriginalFilename", "PipBar.exe")
        .set("InternalName", "PipBar")
        .set("LegalCopyright", "PIP BAR, fork of Smooth by fursonek, GPL-3.0");
    if let Err(e) = r.compile() {
        // The program works without it, for those who build without the resource compiler.
        println!("cargo:warning=no icon: {e}");
    }
}
