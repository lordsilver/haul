use crate::host;
use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn matches(url: &str) -> bool {
    let needle = std::env::var("CF_REWRITE_MATCH").unwrap_or_else(|_| "challenge-platform".into());
    url.contains(&needle)
}

fn directory() -> std::path::PathBuf {
    match std::env::var("CF_REWRITE_DUMP") {
        Ok(path) => std::path::PathBuf::from(path),
        Err(_) => std::env::temp_dir().join("cf-rewrite"),
    }
}

pub fn script(url: &str, source: &str) -> Option<String> {
    if source.len() < 1024 || !matches(url) {
        return None;
    }
    if let Ok(path) = std::env::var("CF_REWRITE_FILE") {
        let replacement = std::fs::read_to_string(path).ok()?;
        host::log(format!(
            "rewrite {} bytes to {} bytes from file {}",
            source.len(),
            replacement.len(),
            &url[..url.floor_char_boundary(80)]
        ));
        return Some(replacement);
    }
    let command = std::env::var("CF_REWRITE_CMD").ok()?;
    let directory = directory();
    std::fs::create_dir_all(&directory).ok()?;
    let index = COUNTER.fetch_add(1, Ordering::Relaxed);
    let input = directory.join(format!("script-{index}.js"));
    let output = directory.join(format!("script-{index}.deobf.js"));
    std::fs::File::create(&input)
        .and_then(|mut file| file.write_all(source.as_bytes()))
        .ok()?;

    let mut parts = command.split_whitespace();
    let program = parts.next()?;
    let started = std::time::Instant::now();
    let status = Command::new(program)
        .args(parts)
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .status()
        .ok()?;
    let rewritten = std::fs::read_to_string(&output).ok()?;
    if !status.success() || rewritten.is_empty() {
        host::log(format!("rewrite failed {} {}", status, url));
        return None;
    }
    host::log(format!(
        "rewrite {} bytes to {} bytes in {:.1} s {}",
        source.len(),
        rewritten.len(),
        started.elapsed().as_secs_f64(),
        &url[..url.floor_char_boundary(100)]
    ));
    Some(rewritten)
}
