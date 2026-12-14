//! Default locations and file-name hygiene.

use std::path::{Path, PathBuf};

/// `$HAUL_DATA_DIR`, else Haul's folder in the platform's local data
/// directory: `%LOCALAPPDATA%\Haul` on Windows, which is also the folder the
/// uninstaller deletes when asked to remove the app's data (a per-user install
/// puts the program in `%LOCALAPPDATA%\Programs\Haul`), and
/// `~/.local/share/haul` on Linux. It holds `config.toml`, the queue, the logs,
/// the instance lock and every browser profile ([`webview`]).
pub fn data_dir() -> PathBuf {
    let name = if cfg!(windows) { "Haul" } else { "haul" };
    std::env::var_os("HAUL_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::data_local_dir().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from("haul-data"))
}

/// Where the desktop app keeps its browser data: the main window's under
/// `main`, and the profiles it passes pages in under `chromium`
/// ([`pass_profiles`]).
pub fn webview(data_dir: &Path) -> PathBuf {
    data_dir.join("webview")
}

/// The main window's browser data.
pub fn main_webview(data_dir: &Path) -> PathBuf {
    webview(data_dir).join("main")
}

/// Where the desktop app keeps the browser profiles it passes pages in, one
/// per site, beside the last picture of each site's page that wanted a person
/// ([`wants_person_shot`]), which a report carries.
pub fn pass_profiles(data_dir: &Path) -> PathBuf {
    webview(data_dir).join("chromium")
}

/// The profile `site`'s pages are passed in: the first browser's among
/// [`pass_profiles`], and the second's (Chrome, the only browser tried after
/// another, Edge) in `chrome` there, since Edge's profile is not Chrome's to
/// open.
pub fn pass_profile(data_dir: &Path, site: &str, second: bool) -> PathBuf {
    let site = safe(site);
    match second {
        false => pass_profiles(data_dir).join(site),
        true => pass_profiles(data_dir).join("chrome").join(site),
    }
}

/// The picture of `site`'s last page that wanted a person, among the
/// profiles ([`pass_profiles`]).
pub fn wants_person_shot(data_dir: &Path, site: &str) -> PathBuf {
    pass_profiles(data_dir).join(format!("{}{WANTS_PERSON}", safe(site)))
}

/// How such a picture's file name ends.
pub const WANTS_PERSON: &str = "-wants-person.png";

/// `dir/name` unless something is there already; then the first free
/// `name (1).ext`, `name (2).ext` and so on, as browsers number their
/// downloads. A `.tar.*` archive keeps its double extension together.
pub fn unused_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let lower = name.to_ascii_lowercase();
    let split = ["tar.gz", "tar.bz2", "tar.xz", "tar.zst"]
        .iter()
        .find(|ext| lower.ends_with(&format!(".{ext}")) && name.len() > ext.len() + 1)
        .map(|ext| name.len() - ext.len() - 1)
        .or_else(|| name.rfind('.').filter(|&i| i > 0))
        .unwrap_or(name.len());
    let (stem, ext) = name.split_at(split);
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|path| !path.exists())
        .expect("some number is free")
}

/// The user's Downloads folder plus `Haul`.
pub fn download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
        .map(|d| d.join("Haul"))
        .unwrap_or_else(|| PathBuf::from("downloads"))
}

/// Device names Windows refuses as file names, with or without an extension.
const RESERVED: [&str; 26] = [
    "CON", "CONIN$", "CONOUT$", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4",
    "COM5", "COM6", "COM7", "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6",
    "LPT7", "LPT8", "LPT9",
];

/// Unicode bidirectional control characters that can spoof a file's extension.
pub(crate) fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Whether `name`'s stem is a Windows reserved device name (including
/// superscript `COM¹..³` / `LPT¹..³` aliases recognized by Win32).
pub(crate) fn is_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    if (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        && let Some(d) = chars.next()
        && chars.next().is_none()
    {
        return matches!(d, '\u{00B9}' | '\u{00B2}' | '\u{00B3}');
    }
    false
}

const MAX_NAME: usize = 200;

/// Turns a name a host sent into a single path component that is valid on
/// every platform and cannot climb out of the download folder.
pub fn safe(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| !is_bidi(c))
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches([' ', '.']);
    if trimmed.is_empty() {
        return "file".into();
    }
    let mut out = if is_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };
    if out.len() > MAX_NAME {
        let lower = out.to_ascii_lowercase();
        let tail = ["tar.gz", "tar.bz2", "tar.xz", "tar.zst"]
            .iter()
            .find_map(|ext| {
                let suffix = format!(".{ext}");
                lower
                    .ends_with(&suffix)
                    .then(|| out[out.len() - suffix.len()..].to_string())
            })
            .or_else(|| {
                crate::parts::archive_base(&out)
                    .map(|base| out[base.len()..].to_string())
                    .filter(|s| s.len() <= 24)
            })
            .or_else(|| {
                out.rfind('.')
                    .map(|i| out[i..].to_string())
                    .filter(|e| e.len() <= 16)
            })
            .unwrap_or_default();
        let mut cut = MAX_NAME - tail.len();
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out = format!("{}{tail}", &out[..cut]);
        // Truncating without a tail can land on a trailing space or dot, which
        // Windows strips silently.
        let trimmed = out.trim_matches([' ', '.']);
        if trimmed.is_empty() {
            return "file".into();
        }
        out = if is_reserved_name(trimmed) {
            format!("_{trimmed}")
        } else {
            trimmed.to_string()
        };
    }
    out
}

/// Turns a folder the user named, such as `Hosts/pixeldrain`, into a path
/// inside the download folder: each part made [`safe`], and empty parts and
/// parts of only dots (`.`, `..`) dropped, so it cannot lead anywhere else.
pub fn subfolder(value: &str) -> PathBuf {
    value
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|part| !part.trim_matches([' ', '.']).is_empty())
        .map(safe)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{safe, subfolder, unused_name};

    #[test]
    fn safe_names() {
        assert_eq!(safe("a/b\\c:d*e?.rar"), "a_b_c_d_e_.rar");
        assert_eq!(safe(" ..hidden. "), "hidden");
        assert_eq!(safe(".."), "file");
        assert_eq!(safe("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe("con.txt"), "_con.txt");
        assert_eq!(safe("con .txt"), "_con .txt");
        assert_eq!(safe("CONIN$.txt"), "_CONIN$.txt");
        assert_eq!(safe("COM\u{00B9}.rar"), "_COM\u{00B9}.rar");
        assert_eq!(safe("tab\there"), "tab_here");
        assert_eq!(safe("a\u{007f}b\u{202e}rar.exe"), "a_brar.exe");
        let dot_at_cut = format!("{}.{}", "x".repeat(199), "y".repeat(20));
        let trimmed = safe(&dot_at_cut);
        assert!(!trimmed.ends_with('.'), "{trimmed}");
        let long = format!("{}.part01.rar", "x".repeat(300));
        let s = safe(&long);
        assert!(s.len() <= 200 && s.ends_with(".part01.rar"), "{s}");
        let long_tar = format!("{}.tar.gz", "x".repeat(300));
        let st = safe(&long_tar);
        assert!(st.len() <= 200 && st.ends_with(".tar.gz"), "{st}");
    }

    #[test]
    fn subfolders_stay_inside() {
        assert_eq!(subfolder("pixeldrain"), Path::new("pixeldrain"));
        assert_eq!(
            subfolder(" Hosts\\pixel:drain/ "),
            Path::new("Hosts").join("pixel_drain")
        );
        assert_eq!(subfolder("../../etc"), Path::new("etc"));
        assert_eq!(subfolder("/abs/./x/"), Path::new("abs").join("x"));
        assert_eq!(
            subfolder("C:\\Downloads"),
            Path::new("C_").join("Downloads")
        );
        assert_eq!(subfolder(" / .. / ... "), PathBuf::new());
        assert_eq!(subfolder(" . . / .. . "), PathBuf::new());
    }

    #[test]
    fn taken_names_are_numbered() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let next = |name: &str| unused_name(d, name).file_name().unwrap().to_owned();
        assert_eq!(next("a.iso"), "a.iso");
        for f in [
            "a.iso",
            "a (1).iso",
            "b.tar.gz",
            "README",
            ".env",
            "c.part1.rar",
        ] {
            std::fs::write(d.join(f), "").unwrap();
        }
        assert_eq!(next("a.iso"), "a (2).iso");
        assert_eq!(next("b.tar.gz"), "b (1).tar.gz");
        assert_eq!(next("README"), "README (1)");
        assert_eq!(next(".env"), ".env (1)");
        assert_eq!(next("c.part1.rar"), "c.part1 (1).rar");
    }
}
