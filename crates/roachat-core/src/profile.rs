//! The user's own profile (name, about, avatar) and attachment checks.
//!
//! Profiles and files travel only peer to peer (see `transport::Direct`); each side
//! keeps its copy locally.

use anyhow::{bail, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};

pub const MAX_NAME_CHARS: usize = 32;
pub const MAX_INFO_CHARS: usize = 160;
/// Avatars are scaled down by the app before saving; this is a sanity cap.
pub const MAX_AVATAR: usize = 64 * 1024;
/// Largest file that can be sent.
pub const MAX_FILE: u64 = 50 * 1024 * 1024;
/// File piece size (the P2P request limit is 1 MiB).
pub const CHUNK: usize = 256 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub info: String,
    /// `data:` URL, or empty.
    pub avatar: String,
}

/// Trims and checks a profile name and about text.
pub fn check_text(name: &str, info: &str) -> Result<(String, String)> {
    let name = name.trim().to_string();
    let info = info.trim().to_string();
    if name.chars().count() > MAX_NAME_CHARS {
        bail!("name is longer than {MAX_NAME_CHARS} characters");
    }
    if info.chars().count() > MAX_INFO_CHARS {
        bail!("about is longer than {MAX_INFO_CHARS} characters");
    }
    if name.chars().chain(info.chars()).any(|c| c.is_control() && c != '\n') {
        bail!("control characters are not allowed");
    }
    Ok((name, info))
}

fn image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"GIF8") {
        Some("image/gif")
    } else {
        None
    }
}

/// An avatar must be a small JPEG, PNG, WebP or GIF.
pub fn check_avatar(b: &[u8]) -> Result<()> {
    if b.len() > MAX_AVATAR {
        bail!("avatar is too big ({} KiB, max {} KiB)", b.len() / 1024, MAX_AVATAR / 1024);
    }
    if image_mime(b).is_none() {
        bail!("avatar is not a JPEG, PNG, WebP or GIF image");
    }
    Ok(())
}

pub fn data_url(b: &[u8]) -> String {
    match image_mime(b) {
        Some(m) => format!("data:{m};base64,{}", base64::engine::general_purpose::STANDARD.encode(b)),
        None => String::new(),
    }
}

/// Bytes of a `data:...;base64,` URL; None for an empty or malformed one.
pub fn parse_data_url(url: &str) -> Option<Vec<u8>> {
    let (head, data) = url.split_once(',')?;
    if !head.starts_with("data:") || !head.ends_with(";base64") {
        return None;
    }
    base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()
}

/// Invisible formatting characters: bidi overrides ("photo\u{202E}gpj.exe" shows as
/// "photoexe.jpg"), zero-width spaces and joiners, soft hyphen, BOM.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}')
}

/// A file name safe to show and to store: no paths, no control or invisible characters,
/// at most 120 chars. No dots or spaces at the end either: Windows drops them when it
/// creates the file, so "evil.exe." would pass the extension check and land as "evil.exe".
pub fn clean_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| !c.is_control() && !is_invisible(c) && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .take(120)
        .collect();
    let cleaned = cleaned
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

/// Files that run code when opened (double-click / "open with the default app").
const EXEC_EXT: &[&str] = &[
    // Windows programs, installers, libraries
    "exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "msp", "msu", "com", "scr", "pif", "cpl", "dll",
    "ocx", "sys", "drv", "efi", "xll", "wll", "ppkg", "diagcab", "gadget", "application", "appref-ms", "xbap",
    "vsto", "appinstaller",
    // Windows scripts and script hosts
    "bat", "cmd", "ps1", "ps1xml", "ps2", "ps2xml", "psc1", "psc2", "psd1", "psm1", "pssc", "msh", "msh1",
    "msh2", "mshxml", "msh1xml", "msh2xml", "vb", "vbs", "vbe", "js", "jse", "ws", "wsf", "wsc", "wsh", "sct",
    "hta", "mht", "mhtml", "chm", "hlp", "msc", "reg", "inf", "ins", "isp", "its", "jnlp", "mof", "scf", "shb",
    "shs", "prf", "rdp",
    // Windows shortcuts and shell links
    "lnk", "url", "website", "settingcontent-ms", "library-ms", "searchconnector-ms", "search-ms", "theme",
    "themepack", "deskthemepack",
    // Disk images: mounting one exposes its programs without the "from the Internet" mark
    "iso", "img", "vhd", "vhdx", "wim",
    // Access databases with macros
    "ade", "adp", "mda", "mdb", "mde", "accda", "accdb", "accde", "accdr", "accdt",
    // Cross-platform interpreters
    "jar", "class", "py", "pyw", "pyz", "pyzw", "pyc", "pyo", "pl", "rb", "php", "lua", "tcl",
    // Android
    "apk", "apks", "aab", "xapk", "apkm", "dex",
    // macOS
    "app", "dmg", "pkg", "mpkg", "command", "tool", "terminal", "scpt", "scptd", "applescript", "workflow",
    "action", "osx", "webloc", "inetloc", "fileloc", "kext",
    // Linux
    "deb", "rpm", "sh", "bash", "zsh", "csh", "ksh", "run", "elf", "so", "appimage", "desktop",
    "flatpakref", "snap",
];

/// Programs and scripts are not transferred or opened: by extension, or by the start of
/// the file. `name` should come through `clean_file_name` (it is normalised again here).
pub fn is_executable(name: &str, head: &[u8]) -> bool {
    let lower = clean_file_name(name).to_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if EXEC_EXT.contains(&ext) {
        return true;
    }
    head.starts_with(b"MZ")                      // Windows PE
        || head.starts_with(b"\x7fELF")          // Linux
        || head.starts_with(&[0xCF, 0xFA, 0xED, 0xFE]) // Mach-O 64
        || head.starts_with(&[0xCE, 0xFA, 0xED, 0xFE]) // Mach-O 32
        || head.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE]) // Mach-O universal / Java class
        || head.starts_with(b"dex\n")            // Android
        || head.starts_with(b"#!") // scripts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executables_are_refused() {
        assert!(is_executable("setup.EXE", b""));
        assert!(is_executable("photo.jpg", b"MZ\x90\x00"));
        assert!(is_executable("notes.txt", b"#!/bin/sh\n"));
        assert!(!is_executable("photo.jpg", &[0xFF, 0xD8, 0xFF]));
        assert!(!is_executable("report.pdf", b"%PDF-1.7"));
        // Windows drops trailing dots and spaces when it creates the file.
        assert!(is_executable("evil.exe.", b""));
        assert!(is_executable("evil.exe . .", b""));
        assert!(is_executable("evil.EXE\u{200B}", b""));
        assert!(is_executable("photo\u{202E}gpj.exe", b""));
        for n in ["a.chm", "a.iso", "a.pyzw", "a.desktop", "a.settingcontent-ms", "a.appref-ms", "a.rdp", "a.wsc"] {
            assert!(is_executable(n, b""), "{n}");
        }
    }

    #[test]
    fn names_lose_trailing_dots_and_invisible_chars() {
        assert_eq!(clean_file_name("evil.exe."), "evil.exe");
        assert_eq!(clean_file_name("evil.exe . "), "evil.exe");
        assert_eq!(clean_file_name("photo\u{202E}gpj.exe"), "photogpj.exe");
        assert_eq!(clean_file_name(".hidden"), "hidden");
    }

    #[test]
    fn names_and_avatars() {
        assert_eq!(clean_file_name("..\\..\\evil/a.png"), "a.png");
        assert_eq!(clean_file_name("..."), "file");
        assert!(check_text(&"я".repeat(32), "").is_ok());
        assert!(check_text(&"я".repeat(33), "").is_err());
        assert!(check_text("", &"x".repeat(161)).is_err());
        let png = b"\x89PNG\r\n\x1a\nrest".to_vec();
        let url = data_url(&png);
        assert!(url.starts_with("data:image/png;base64,"));
        assert_eq!(parse_data_url(&url).unwrap(), png);
        assert!(check_avatar(b"not an image").is_err());
    }
}
