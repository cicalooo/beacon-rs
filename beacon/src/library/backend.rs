use std::path::Path;
use std::sync::Arc;

use time::OffsetDateTime;

use crate::content::{self, Object, Page, Resource};
use crate::meta;
use crate::store::{Item, ProbeState, ROOT_PARENT, Store};
use crate::thumbs::{self, ThumbError, Thumbnailer};

#[derive(Clone)]
pub struct Backend {
    store: Arc<Store>,
    thumbs: Option<Arc<Thumbnailer>>,
}

impl Backend {
    pub fn new(store: Arc<Store>, thumbs: Option<Arc<Thumbnailer>>) -> Self {
        Self { store, thumbs }
    }

    pub fn object(&self, id: &str) -> Result<Object, String> {
        if id == content::ROOT_ID {
            let root_count = self.store.count_children(ROOT_PARENT).unwrap_or(0);
            return Ok(Object {
                id: content::ROOT_ID.to_string(),
                parent_id: "-1".to_string(),
                title: "Beacon".to_string(),
                class: "object.container.storageFolder".to_string(),
                is_container: true,
                child_count: root_count,
                date: String::new(),
                resources: Vec::new(),
                subtitle_id: String::new(),
                subtitle_kind: String::new(),
                artwork_id: String::new(),
                artwork_mime: String::new(),
            });
        }
        let path = content::decode_id(id)?;
        let it = self.store.get(&path).map_err(|e| e.to_string())?;
        let child_count = if it.is_dir {
            self.store.count_children(&it.path).unwrap_or(0)
        } else {
            0
        };
        Ok(self.to_object(it, child_count))
    }

    pub fn children(&self, id: &str, page: Page) -> Result<(Vec<Object>, i64), String> {
        let parent = if id == content::ROOT_ID {
            ROOT_PARENT.to_string()
        } else {
            content::decode_id(id)?
        };
        let total = self
            .store
            .count_children(&parent)
            .map_err(|e| e.to_string())?;
        let rows = self
            .store
            .children(&parent, page.offset, page.limit, page.desc)
            .map_err(|e| e.to_string())?;
        let objs = rows
            .into_iter()
            .map(|r| self.to_object(r.item, r.child_count))
            .collect();
        Ok((objs, total))
    }

    pub fn search(
        &self,
        title_substr: Option<&str>,
        class_prefix: Option<&str>,
        page: Page,
    ) -> Result<(Vec<Object>, i64), String> {
        let (rows, total) = self
            .store
            .search(
                title_substr,
                class_prefix,
                page.offset,
                page.limit,
                page.desc,
            )
            .map_err(|e| e.to_string())?;
        let objs = rows
            .into_iter()
            .map(|r| self.to_object(r.item, r.child_count))
            .collect();
        Ok((objs, total))
    }

    pub fn file_path(&self, id: &str) -> Result<String, String> {
        let path = content::decode_id(id)?;
        let it = self.store.get(&path).map_err(|e| e.to_string())?;
        if it.is_dir {
            return Err(format!("library: {path} is a directory"));
        }
        Ok(it.path)
    }

    pub fn subtitle_path(&self, id: &str) -> Result<(String, &'static str), String> {
        let path = content::decode_id(id)?;
        let it = self.store.get(&path).map_err(|e| e.to_string())?;
        if it.sub_path.is_empty() {
            return Err(format!("library: no subtitle for {path}"));
        }
        let kind = meta::kind_for_path(&it.sub_path);
        Ok((it.sub_path, kind))
    }

    pub async fn artwork(&self, id: &str) -> Result<(String, &'static str), String> {
        let tn = self
            .thumbs
            .as_ref()
            .ok_or_else(|| "library: artwork disabled".to_string())?;
        let path = content::decode_id(id)?;
        let it = self.store.get(&path).map_err(|e| e.to_string())?;

        // 1. Prefer cached sidecar/folder poster (avoids read_dir and transcoding).
        if !it.art_path.is_empty() && Path::new(&it.art_path).is_file() {
            let mime = poster_mime(&it.art_path);
            return Ok((it.art_path, mime));
        }
        if (it.probed == ProbeState::Pending || !it.art_path.is_empty())
            && let Some(poster) = thumbs::find_poster(Path::new(&it.path))
        {
            let mime = poster_mime(&poster);
            return Ok((poster, mime));
        }

        // 2. Generate from media itself via ffmpeg (-hwaccel none, serialized 1 job at a time).
        if it.class.contains("videoItem") {
            let seek = seek_seconds(&it.duration);
            let jpg = tn
                .frame(&it.path, it.mtime, seek)
                .await
                .map_err(|e| format_thumb_err(&it.path, e))?;
            Ok((jpg.to_string_lossy().into_owned(), "image/jpeg"))
        } else if it.class.contains("audioItem") {
            // Skip spawning ffmpeg for probed audio tracks known to have no embedded cover.
            if it.probed == ProbeState::Done && !it.has_cover {
                return Err(format!("library: no embedded cover for {}", it.path));
            }
            let jpg = tn
                .cover(&it.path, it.mtime)
                .await
                .map_err(|e| format_thumb_err(&it.path, e))?;
            Ok((jpg.to_string_lossy().into_owned(), "image/jpeg"))
        } else {
            Err(format!("library: no artwork for {}", it.path))
        }
    }

    fn to_object(&self, it: Item, child_count: i64) -> Object {
        let parent_id = if it.parent == ROOT_PARENT {
            content::ROOT_ID.to_string()
        } else {
            content::encode_id(&it.parent)
        };
        let id = content::encode_id(&it.path);

        if it.is_dir {
            return Object {
                id,
                parent_id,
                title: it.name,
                class: "object.container.storageFolder".to_string(),
                is_container: true,
                child_count,
                date: String::new(),
                resources: Vec::new(),
                subtitle_id: String::new(),
                subtitle_kind: String::new(),
                artwork_id: String::new(),
                artwork_mime: String::new(),
            };
        }

        let date = if it.mtime > 0 {
            OffsetDateTime::from_unix_timestamp(it.mtime)
                .ok()
                .map(|d| format!("{:04}-{:02}-{:02}", d.year(), d.month() as u8, d.day()))
                .unwrap_or_default()
        } else {
            String::new()
        };

        let (subtitle_id, subtitle_kind) = if !it.sub_path.is_empty() {
            (id.clone(), meta::kind_for_path(&it.sub_path).to_string())
        } else {
            (String::new(), String::new())
        };

        let (artwork_id, artwork_mime) = if let Some(tn) = &self.thumbs {
            if !it.art_path.is_empty() {
                (id.clone(), poster_mime(&it.art_path).to_string())
            } else if tn.available() && it.class.contains("videoItem") {
                (id.clone(), "image/jpeg".to_string())
            } else {
                (String::new(), String::new())
            }
        } else {
            (String::new(), String::new())
        };

        Object {
            id: id.clone(),
            parent_id,
            title: content::display_title(&it.name).to_string(),
            class: it.class,
            is_container: false,
            child_count: 0,
            date,
            resources: vec![Resource {
                protocol_info: content::protocol_info(&it.mime),
                media_id: id,
                size: it.size,
                duration: it.duration,
                resolution: it.resolution,
            }],
            subtitle_id,
            subtitle_kind,
            artwork_id,
            artwork_mime,
        }
    }
}

fn format_thumb_err(path: &str, e: ThumbError) -> String {
    format!("{e} ({path})")
}

fn seek_seconds(duration: &str) -> i32 {
    let total = parse_hms(duration);
    if total <= 0 {
        return 10;
    }
    (total / 10).clamp(4, 600)
}

fn parse_hms(s: &str) -> i32 {
    let mut parts = s.split(':');
    let (Some(h), Some(m), Some(sec), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return 0;
    };
    let (Ok(h), Ok(m), Ok(sec)) = (h.parse::<i32>(), m.parse::<i32>(), sec.parse::<i32>()) else {
        return 0;
    };
    h * 3600 + m * 60 + sec
}

fn poster_mime(path: &str) -> &'static str {
    if path.to_ascii_lowercase().ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    }
}
