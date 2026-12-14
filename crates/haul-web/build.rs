//! Embeds the built web UI (`ui/dist`, which `pnpm build` in `ui/` writes and
//! git keeps, so a build needs no Node) as a table of routes, content types
//! and bytes.

use std::{
    env,
    fmt::Write,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use flate2::{Compression, write::GzEncoder};

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; build the UI with `pnpm build` in crates/haul-web/ui",
            dir.display()
        )
    });
    for entry in entries {
        let path = entry.expect("UI file").path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        Some("png") => "image/png",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn compressible(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("html" | "css" | "js" | "svg" | "json")
    )
}

/// FNV-1a 64-bit digest formatted as a strong ETag (`"<16 hex>"`).
fn etag(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("\"{h:016x}\"")
}

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    let dist = root.join("ui").join("dist");
    println!("cargo::rerun-if-changed={}", dist.display());
    let assets = dist.join("assets");
    if assets.is_dir() {
        println!("cargo::rerun-if-changed={}", assets.display());
    }
    let mut all = Vec::new();
    files(&dist, &mut all);
    all.sort();
    for path in &all {
        println!("cargo::rerun-if-changed={}", path.display());
    }
    let gz_dir = out_dir.join("ui-gz");
    let _ = fs::remove_dir_all(&gz_dir);
    fs::create_dir_all(&gz_dir).expect("create compressed asset dir");
    let mut table = String::from(
        "/// The UI, built into the binary.\n\
         pub(crate) const ASSETS: &[Asset] = &[\n",
    );
    for (idx, path) in all.iter().enumerate() {
        let file = path
            .strip_prefix(&dist)
            .expect("under dist")
            .to_string_lossy()
            .replace('\\', "/");
        let route = if file == "index.html" {
            "/".to_string()
        } else {
            format!("/{file}")
        };
        let raw = fs::read(path).expect("read UI asset");
        let tag = etag(&raw);
        let (gzipped, embedded_path) = if compressible(path) {
            let mut enc = GzEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&raw).expect("gzip UI asset");
            let compressed = enc.finish().expect("finish gzip UI asset");
            if compressed.len() < raw.len() {
                let gz_path = gz_dir.join(format!("{idx}.gz"));
                fs::write(&gz_path, compressed).expect("write compressed UI asset");
                (true, gz_path)
            } else {
                (false, path.clone())
            }
        } else {
            (false, path.clone())
        };
        writeln!(
            table,
            "    Asset {{ route: {route:?}, file: {file:?}, content_type: {:?}, etag: {tag:?}, gzipped: {gzipped}, body: include_bytes!({:?}) }},",
            content_type(path),
            embedded_path.display().to_string()
        )
        .expect("write to a string");
    }
    table.push_str("];\n");
    let out = out_dir.join("assets.rs");
    fs::write(out, table).expect("write the asset table");
}
