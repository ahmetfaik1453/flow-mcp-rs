use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::util::{now_ms, sanitize_name};

pub const IS_MAC: bool = cfg!(target_os = "macos");
pub const IS_WIN: bool = cfg!(target_os = "windows");

pub const COMPUTER: &str = if IS_MAC {
    "this Mac"
} else if IS_WIN {
    "this PC"
} else {
    "this computer"
};

pub const BIN: &str = if IS_MAC {
    "the Mac's Trash"
} else if IS_WIN {
    "the Recycle Bin"
} else {
    "the Trash"
};

pub const LOCAL_ENGINE: &str = if IS_MAC {
    "macOS voice"
} else if IS_WIN {
    "Windows voice"
} else {
    "System voice"
};

pub const PLATFORM_NAME: &str = if IS_MAC {
    "darwin"
} else if IS_WIN {
    "win32"
} else {
    "linux"
};

pub const FFMPEG_HINT: &str = if IS_MAC {
    "brew install ffmpeg"
} else if IS_WIN {
    "winget install Gyan.FFmpeg"
} else {
    "sudo apt install ffmpeg"
};

pub const WHISPER_HINT: &str = if IS_MAC {
    "brew install whisper-cpp"
} else if IS_WIN {
    "download whisper-cli from github.com/ggml-org/whisper.cpp/releases and put it on your PATH (or set FLOW_MCP_WHISPER)"
} else {
    "install whisper.cpp so whisper-cli is on your PATH"
};

pub fn user_home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    if let Ok(h) = env::var("USERPROFILE") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    PathBuf::from("/tmp")
}

pub fn flow_home_dir() -> PathBuf {
    if let Ok(v) = env::var("FLOW_MCP_HOME") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    user_home_dir().join(".flow-mcp")
}

pub fn profile_dir() -> PathBuf {
    flow_home_dir().join("chrome-profile")
}

pub fn output_root() -> PathBuf {
    if let Ok(v) = env::var("FLOW_MCP_OUTPUT") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    user_home_dir().join("flow-mcp-out")
}

pub fn project_dir(project: &str) -> PathBuf {
    output_root().join(sanitize_name(project))
}

pub fn server_port() -> u16 {
    env::var("FLOW_MCP_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(8787)
}

pub fn cdp_port() -> u16 {
    env::var("FLOW_MCP_CDP_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(9333)
}

pub fn token_file() -> PathBuf {
    flow_home_dir().join("token")
}

pub fn upload_dir() -> PathBuf {
    flow_home_dir().join("uploads")
}

pub fn captions_cache_dir() -> PathBuf {
    flow_home_dir().join("captions")
}

pub fn models_dir() -> PathBuf {
    flow_home_dir().join("models")
}

pub fn downloads_dir() -> PathBuf {
    flow_home_dir().join("downloads")
}

pub fn system_downloads_dir() -> PathBuf {
    user_home_dir().join("Downloads")
}

pub fn ffmpeg_bin() -> String {
    env::var("FLOW_MCP_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string())
}

pub fn ffprobe_bin() -> String {
    env::var("FLOW_MCP_FFPROBE").unwrap_or_else(|_| "ffprobe".to_string())
}

pub fn whisper_bin() -> String {
    env::var("FLOW_MCP_WHISPER").unwrap_or_else(|_| "whisper-cli".to_string())
}

pub fn say_bin() -> String {
    env::var("FLOW_MCP_SAY").unwrap_or_else(|_| "say".to_string())
}

pub fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub fn powershell(script: &str) -> Result<String, String> {
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .map_err(|e| format!("powershell failed: {}", e))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Checks if `file` is strictly inside `dir` (resolving symlinks/.. cleanly).
pub fn inside_dir(file: &Path, dir: &Path) -> bool {
    let canon_dir = match fs::canonicalize(dir) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let canon_file = match fs::canonicalize(file) {
        Ok(p) => p,
        Err(_) => return false,
    };
    canon_file != canon_dir && canon_file.starts_with(&canon_dir)
}

/// Moves a file or folder to the OS Trash / Recycle Bin without permanent deletion.
pub fn move_to_bin(target: &Path) -> Result<String, String> {
    if IS_MAC {
        let bin = user_home_dir().join(".Trash");
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("item");
        let mut dest = bin.join(name);
        if dest.exists() {
            let stem = target
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(name);
            let ext = target
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e))
                .unwrap_or_default();
            dest = bin.join(format!("{}-{}{}", stem, now_ms(), ext));
        }
        fs::rename(target, &dest).map_err(|e| format!("Could not move to Trash: {}", e))?;
        return Ok(dest.to_string_lossy().into_owned());
    }
    if IS_WIN {
        let kind = if target.is_dir() {
            "DeleteDirectory"
        } else {
            "DeleteFile"
        };
        let t = target.to_string_lossy();
        let script = format!(
            "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::{}({}, 'OnlyErrorDialogs', 'SendToRecycleBin')",
            kind,
            ps_quote(&t)
        );
        powershell(&script)?;
        return Ok(BIN.to_string());
    }
    let gio = Command::new("gio")
        .args(["trash", &target.to_string_lossy()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Ok(st) = gio {
        if st.success() {
            return Ok(BIN.to_string());
        }
    }
    let bin = user_home_dir().join(".local/share/Trash/files");
    fs::create_dir_all(&bin).map_err(|e| format!("Could not create Trash dir: {}", e))?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("item");
    let dest = bin.join(format!("{}-{}", name, now_ms()));
    if fs::rename(target, &dest).is_err() {
        if target.is_file() {
            fs::copy(target, &dest).map_err(|e| format!("Could not copy to Trash: {}", e))?;
            fs::remove_file(target).map_err(|e| format!("Could not remove original after Trash copy: {}", e))?;
        } else {
            return Err("Could not move directory to Trash across filesystems.".to_string());
        }
    }
    Ok(dest.to_string_lossy().into_owned())
}

/// Unpacks a ZIP archive using system `tar` (bsdtar) or `unzip`, returning all extracted file paths.
pub fn extract_zip(zip: &Path, dest: &Path) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(dest).map_err(|e| format!("mkdir failed: {}", e))?;
    let zip_s = zip.to_string_lossy();
    let dest_s = dest.to_string_lossy();
    let ok = Command::new("unzip")
        .args(["-o", "-q", &zip_s, "-d", &dest_s])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        let tar_ok = Command::new("tar")
            .args(["-xf", &zip_s, "-C", &dest_s])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !tar_ok {
            return Err(format!("Could not extract ZIP archive: {}", zip_s));
        }
    }
    let mut files = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_s = name.to_string_lossy();
                if name_s.starts_with('.') || name_s == "__MACOSX" {
                    continue;
                }
                let p = entry.path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
    }
    walk(dest, &mut files);
    Ok(files)
}

/// Opens a URL in the user's default browser (best effort).
pub fn open_url(url: &str) {
    if IS_MAC {
        let _ = Command::new("open")
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else if IS_WIN {
        let _ = Command::new("cmd")
            .args(["/c", "start", "", url])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        let _ = Command::new("xdg-open")
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Sets file permissions to 0o600 on Unix.
pub fn chmod_600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}
