//! Video settings: whether the library includes video files, and whether an
//! Immich import downloads them.

use crate::state::AppState;
use crate::video::{self, VideoConfig};

pub fn videos_get_config(state: &AppState) -> Result<VideoConfig, String> {
    Ok(state.videos.lock().unwrap().clone())
}

/// Saves the video settings and applies `include_videos` to every scan that
/// starts from now on. Files already in the library change at the next scan
/// of their root: the caller rescans when `include_videos` changed.
pub fn videos_set_config(state: &AppState, config: VideoConfig) -> Result<VideoConfig, String> {
    video::save_config(&state.videos_config_path, &config).map_err(|e| format!("writing video settings: {e}"))?;
    video::set_included(config.include_videos);
    *state.videos.lock().unwrap() = config.clone();
    Ok(config)
}

/// Whether ffmpeg and ffprobe are installed and which phone codecs they
/// decode. Starts each program once or twice, so call it off the UI thread.
pub fn videos_tools() -> video::Tools {
    video::tools()
}
