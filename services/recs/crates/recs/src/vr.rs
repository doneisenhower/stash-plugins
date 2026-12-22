//! Recognising VR scenes, so phones and computers can leave them out.
//!
//! A scene is VR if any of:
//! - one of its tags is VR: "VR" as a word ("VR", "VR 180", "SLR VR") or "virtual reality";
//! - its file name follows the DeoVR / HereSphere naming conventions (`_180_sbs`,
//!   `_3dh`, `_mkx200`, `_fisheye190`, …);
//! - its frame is a VR shape: 2:1 (side-by-side 180°) or square (top-bottom 360°) at 4K and up.
//!
//! The file checks run at sync time, and only the yes/no answer is stored: file names never
//! reach the database.

/// Tokens that on their own mark a VR file.
const STRONG: &[&str] = &[
    "vr",
    "sbs",
    "3dh",
    "3dv",
    "mkx200",
    "mkx220",
    "vrca220",
    "fisheye",
    "fisheye190",
    "rf52",
    "oculus",
    "oculusrift",
    "gearvr",
    "psvr",
    "180x180",
    "360x180",
    "180sbs",
    "360sbs",
    "180lr",
    "360lr",
    "180tb",
    "360tb",
];
/// A projection plus a stereo layout also marks one ("_180_lr", "_360_tb").
const PROJECTION: &[&str] = &["180", "190", "200", "220", "360"];
const LAYOUT: &[&str] = &["lr", "rl", "tb", "bt", "ou", "3d"];
/// Smallest width counted as a VR-shaped frame.
const VR_MIN_WIDTH: i32 = 3840;

/// Whether a file's name or frame says VR.
pub fn file_looks_vr(basename: Option<&str>, width: Option<i32>, height: Option<i32>) -> bool {
    if let (Some(w), Some(h)) = (width, height)
        && w >= VR_MIN_WIDTH
        && h > 0
    {
        let ratio = w as f32 / h as f32;
        if (ratio - 2.0).abs() < 0.02 || (ratio - 1.0).abs() < 0.02 {
            return true;
        }
    }
    let Some(name) = basename else {
        return false;
    };
    let stem = name
        .rsplit_once('.')
        .map_or(name, |(s, _)| s)
        .to_lowercase();
    let tokens: Vec<&str> = stem
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.iter().any(|t| STRONG.contains(t)) {
        return true;
    }
    tokens.iter().any(|t| PROJECTION.contains(t)) && tokens.iter().any(|t| LAYOUT.contains(t))
}

/// Whether a tag name marks VR.
pub fn tag_is_vr(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("virtual reality")
        || lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|t| t == "vr")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_follow_vr_conventions() {
        for yes in [
            "Some Scene_180_sbs.mp4",
            "some.scene.180.LR.mp4",
            "scene_3dh_8K.mp4",
            "Scene - MKX200.mp4",
            "scene_fisheye190_alpha.mkv",
            "scene_VR.mp4",
            "scene_360_TB.mp4",
            "scene_oculus_5k.mp4",
        ] {
            assert!(file_looks_vr(Some(yes), Some(1920), Some(1080)), "{yes}");
        }
        for no in [
            "Episode 180.mp4",  // a number alone isn't VR
            "scene_lr_cut.mp4", // a layout alone isn't either
            "vrooom.mp4",       // only whole tokens count
            "Overview 4K HDR.mp4",
            "scene.mp4",
        ] {
            assert!(!file_looks_vr(Some(no), Some(3840), Some(2160)), "{no}");
        }
        assert!(!file_looks_vr(None, None, None));
    }

    #[test]
    fn vr_shaped_frames_at_4k_and_up() {
        assert!(file_looks_vr(None, Some(5760), Some(2880))); // 2:1 side-by-side
        assert!(file_looks_vr(None, Some(4096), Some(4096))); // square top-bottom
        assert!(
            !file_looks_vr(None, Some(1920), Some(960)),
            "too small to be VR"
        );
        assert!(
            !file_looks_vr(None, Some(3840), Some(2160)),
            "16:9 4K is ordinary"
        );
        assert!(!file_looks_vr(None, Some(3840), Some(0)));
    }

    #[test]
    fn tags_mark_vr() {
        for yes in ["VR", "vr", "VR 180", "SLR VR", "Virtual Reality", "VR-Porn"] {
            assert!(tag_is_vr(yes), "{yes}");
        }
        for no in ["Vroom", "Overview", "DVR", "Server"] {
            assert!(!tag_is_vr(no), "{no}");
        }
    }
}
