use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::path::Path;

pub const ROOT_ID: &str = "0";

/// DLNA flags for streamed media (audio & video): OP=01, CI=0, TM_S|TM_B|HTTP_STALLING|DLNA_V15.
pub const DLNA_FLAGS: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// DLNA flags for still images/artwork: OP=01, CI=0, TM_I|TM_B.
pub const IMAGE_DLNA_FLAGS: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=00D00000000000000000000000000000";

pub fn encode_id(path: &str) -> String {
    URL_SAFE_NO_PAD.encode(path.as_bytes())
}

pub fn decode_id(id: &str) -> Result<String, String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(id.as_bytes())
        .map_err(|e| format!("bad object id: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("non-utf8 object id: {e}"))
}

/// Drops the last extension (matching Go's `filepath.Ext`).
pub fn display_title(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) => {
            if name[idx..].contains('/') {
                name
            } else {
                &name[..idx]
            }
        }
        None => name,
    }
}

/// Returns `(upnp_class, mime_type)` if `name` has a recognized media extension.
pub fn classify(name: &str) -> Option<(&'static str, &'static str)> {
    let ext = Path::new(name).extension()?.to_str()?;
    let mut lower = [0u8; 16];
    let bytes = ext.as_bytes();
    if bytes.len() > lower.len() {
        return None;
    }
    for (i, b) in bytes.iter().enumerate() {
        lower[i] = b.to_ascii_lowercase();
    }
    let ext = std::str::from_utf8(&lower[..bytes.len()]).ok()?;
    Some(match ext {
        // Video
        "mp4" | "m4v" => ("object.item.videoItem", "video/mp4"),
        "mkv" => ("object.item.videoItem", "video/x-matroska"),
        "avi" | "divx" => ("object.item.videoItem", "video/x-msvideo"),
        "mov" => ("object.item.videoItem", "video/quicktime"),
        "wmv" => ("object.item.videoItem", "video/x-ms-wmv"),
        "mpg" | "mpeg" | "vob" => ("object.item.videoItem", "video/mpeg"),
        "ts" | "m2ts" | "mts" => ("object.item.videoItem", "video/mp2t"),
        "flv" => ("object.item.videoItem", "video/x-flv"),
        "webm" => ("object.item.videoItem", "video/webm"),
        "3gp" => ("object.item.videoItem", "video/3gpp"),
        // Audio
        "mp3" => ("object.item.audioItem.musicTrack", "audio/mpeg"),
        "flac" => ("object.item.audioItem.musicTrack", "audio/flac"),
        "aac" => ("object.item.audioItem.musicTrack", "audio/aac"),
        "m4a" => ("object.item.audioItem.musicTrack", "audio/mp4"),
        "ogg" | "oga" => ("object.item.audioItem.musicTrack", "audio/ogg"),
        "opus" => ("object.item.audioItem.musicTrack", "audio/opus"),
        "wav" => ("object.item.audioItem.musicTrack", "audio/wav"),
        "wma" => ("object.item.audioItem.musicTrack", "audio/x-ms-wma"),
        // Images
        "jpg" | "jpeg" => ("object.item.imageItem.photo", "image/jpeg"),
        "png" => ("object.item.imageItem.photo", "image/png"),
        "gif" => ("object.item.imageItem.photo", "image/gif"),
        "bmp" => ("object.item.imageItem.photo", "image/bmp"),
        "webp" => ("object.item.imageItem.photo", "image/webp"),
        _ => return None,
    })
}

pub fn mime_type(name: &str) -> Option<&'static str> {
    classify(name).map(|(_, m)| m)
}

/// Sorted, deduplicated MIME types advertised by ConnectionManager.
pub const KNOWN_MIME_TYPES: &[&str] = &[
    "audio/aac",
    "audio/flac",
    "audio/mp4",
    "audio/mpeg",
    "audio/ogg",
    "audio/opus",
    "audio/wav",
    "audio/x-ms-wma",
    "image/bmp",
    "image/gif",
    "image/jpeg",
    "image/png",
    "image/webp",
    "video/3gpp",
    "video/mp2t",
    "video/mp4",
    "video/mpeg",
    "video/quicktime",
    "video/webm",
    "video/x-flv",
    "video/x-matroska",
    "video/x-ms-wmv",
    "video/x-msvideo",
];

pub fn content_features(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        IMAGE_DLNA_FLAGS
    } else {
        DLNA_FLAGS
    }
}

pub fn transfer_mode_for(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "Interactive"
    } else {
        "Streaming"
    }
}

pub fn protocol_info(mime: &str) -> String {
    format!("http-get:*:{mime}:{}", content_features(mime))
}

#[derive(Debug, Clone)]
pub struct Object {
    pub id: String,
    pub parent_id: String,
    pub title: String,
    pub class: String,
    pub is_container: bool,
    pub child_count: i64,
    pub date: String,
    pub resources: Vec<Resource>,
    pub subtitle_id: String,
    pub subtitle_kind: String,
    pub artwork_id: String,
    pub artwork_mime: String,
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub protocol_info: String,
    pub media_id: String,
    pub size: i64,
    pub duration: String,
    pub resolution: String,
}

#[derive(Debug, Clone, Copy)]
pub struct Page {
    pub offset: i64,
    pub limit: i64,
    pub desc: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let paths = [
            "/volume1/movies/Film.mp4",
            r"C:\Users\ac\Movies\Film.mp4",
            "/media/Ünïcødé — dash/Ep 1.mkv",
            "/media/with spaces/and+plus/and=equals.mp4",
            "/",
        ];
        for p in paths {
            let id = encode_id(p);
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            );
            assert_eq!(decode_id(&id).unwrap(), p);
        }
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(decode_id("not base64!!").is_err());
    }

    #[test]
    fn display_title_strips_extension() {
        assert_eq!(display_title("Film.mp4"), "Film");
        assert_eq!(display_title("Show.S01E01.mkv"), "Show.S01E01");
        assert_eq!(display_title("NoExtension"), "NoExtension");
        assert_eq!(display_title("Trailing.dots..mp4"), "Trailing.dots.");
        assert_eq!(display_title("archive.tar.gz"), "archive.tar");
    }

    #[test]
    fn classify_known_and_unknown() {
        assert_eq!(
            classify("Film.mp4"),
            Some(("object.item.videoItem", "video/mp4"))
        );
        assert_eq!(
            classify("Film.MKV"),
            Some(("object.item.videoItem", "video/x-matroska"))
        );
        assert_eq!(
            classify("Song.flac"),
            Some(("object.item.audioItem.musicTrack", "audio/flac"))
        );
        assert_eq!(
            classify("Photo.jpeg"),
            Some(("object.item.imageItem.photo", "image/jpeg"))
        );
        assert_eq!(classify("notes.txt"), None);
        assert_eq!(classify("Film.srt"), None);
        assert_eq!(classify("noext"), None);
    }

    #[test]
    fn protocol_info_and_dlna_flags() {
        assert_eq!(
            protocol_info("video/mp4"),
            format!("http-get:*:video/mp4:{DLNA_FLAGS}")
        );
        assert_eq!(content_features("image/jpeg"), IMAGE_DLNA_FLAGS);
        assert_eq!(transfer_mode_for("image/png"), "Interactive");
        assert_eq!(transfer_mode_for("video/mp4"), "Streaming");
    }

    #[test]
    fn known_mime_types_sorted_and_deduped() {
        assert!(!KNOWN_MIME_TYPES.is_empty());
        for w in KNOWN_MIME_TYPES.windows(2) {
            assert!(w[0] < w[1], "not strictly sorted: {} >= {}", w[0], w[1]);
        }
    }
}
