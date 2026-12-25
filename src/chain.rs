use std::path::Path;
use tokio::process::Command;

use crate::platform::{ffmpeg_bin, FFMPEG_HINT};

/// Saves the final frame of a video clip so the next scene can start exactly where this one ended.
pub async fn extract_last_frame(video: &str) -> Result<String, String> {
    let p = Path::new(video);
    let stem = match p.extension() {
        Some(ext) => {
            let ext_len = ext.len() + 1;
            &video[..video.len().saturating_sub(ext_len)]
        }
        None => video,
    };
    let out = format!("{}-lastframe.jpg", stem);
    let status = Command::new(ffmpeg_bin())
        .args(["-y", "-sseof", "-0.2", "-i", video, "-update", "1", "-q:v", "2", &out])
        .output()
        .await;
    match status {
        Ok(o) if o.status.success() => Ok(out),
        Ok(o) => Err(format!(
            "chain_previous needs ffmpeg to grab the previous clip's last frame: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "chain_previous needs ffmpeg to grab the previous clip's last frame: ffmpeg is not installed ({})",
            FFMPEG_HINT
        )),
        Err(e) => Err(format!(
            "chain_previous needs ffmpeg to grab the previous clip's last frame: {}",
            e
        )),
    }
}
