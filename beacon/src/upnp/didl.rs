use std::fmt::Write;

use crate::content::{self, Object};
use crate::meta::subtitle_mime;
use crate::upnp::soap::{get_buf, put_buf, write_escaped};

/// Serializes `objs` directly into a pooled DIDL-Lite XML `String` with zero intermediate DOM structs.
/// No `<?xml?>` declaration is emitted because this is embedded inside SOAP `<Result>`.
pub fn build_didl(
    objs: &[Object],
    res_url: impl Fn(&str) -> String,
    sub_url: impl Fn(&str) -> String,
    art_url: impl Fn(&str) -> String,
) -> String {
    let mut b = get_buf();
    b.reserve(256 + objs.len() * 320);
    b.push_str(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
         xmlns:dlna=\"urn:schemas-dlna-org:metadata-1-0/\" \
         xmlns:sec=\"http://www.sec.co.kr/\" \
         xmlns:pv=\"http://www.pv.com/pvns/\">",
    );

    for o in objs {
        if o.is_container {
            b.push_str("<container id=\"");
            write_escaped(&mut b, &o.id);
            b.push_str("\" parentID=\"");
            write_escaped(&mut b, &o.parent_id);
            let _ = write!(
                b,
                "\" restricted=\"1\" childCount=\"{}\"><dc:title>",
                o.child_count
            );
            write_escaped(&mut b, &o.title);
            b.push_str("</dc:title><upnp:class>");
            write_escaped(&mut b, &o.class);
            b.push_str("</upnp:class></container>");
            continue;
        }

        b.push_str("<item id=\"");
        write_escaped(&mut b, &o.id);
        b.push_str("\" parentID=\"");
        write_escaped(&mut b, &o.parent_id);
        b.push_str("\" restricted=\"1\"><dc:title>");
        write_escaped(&mut b, &o.title);
        b.push_str("</dc:title><upnp:class>");
        write_escaped(&mut b, &o.class);
        b.push_str("</upnp:class>");

        if !o.date.is_empty() {
            b.push_str("<dc:date>");
            write_escaped(&mut b, &o.date);
            b.push_str("</dc:date>");
        }

        let artwork = if !o.artwork_id.is_empty() {
            Some(art_url(&o.artwork_id))
        } else {
            None
        };
        let art_mime = if o.artwork_mime.is_empty() {
            "image/jpeg"
        } else {
            o.artwork_mime.as_str()
        };
        let profile = artwork_profile(art_mime);

        if let Some(ref url) = artwork {
            if !profile.is_empty() {
                let _ = write!(b, "<upnp:albumArtURI dlna:profileID=\"{profile}\">");
            } else {
                b.push_str("<upnp:albumArtURI>");
            }
            write_escaped(&mut b, url);
            b.push_str("</upnp:albumArtURI>");
        }

        for r in &o.resources {
            b.push_str("<res protocolInfo=\"");
            write_escaped(&mut b, &r.protocol_info);
            b.push('"');
            if r.size > 0 {
                let _ = write!(b, " size=\"{}\"", r.size);
            }
            if !r.duration.is_empty() {
                b.push_str(" duration=\"");
                write_escaped(&mut b, &r.duration);
                b.push('"');
            }
            if !r.resolution.is_empty() {
                b.push_str(" resolution=\"");
                write_escaped(&mut b, &r.resolution);
                b.push('"');
            }
            b.push('>');
            write_escaped(&mut b, &res_url(&r.media_id));
            b.push_str("</res>");
        }

        if let Some(ref url) = artwork {
            b.push_str("<res protocolInfo=\"http-get:*:");
            write_escaped(&mut b, art_mime);
            b.push(':');
            if !profile.is_empty() {
                let _ = write!(b, "DLNA.ORG_PN={profile};");
            }
            b.push_str(content::content_features(art_mime));
            b.push_str("\">");
            write_escaped(&mut b, url);
            b.push_str("</res>");
        }

        if !o.subtitle_id.is_empty() {
            let sub_mime = subtitle_mime(&o.subtitle_kind);
            let url = sub_url(&o.subtitle_id);
            let _ = write!(b, "<res protocolInfo=\"http-get:*:{sub_mime}:*\">");
            write_escaped(&mut b, &url);
            b.push_str("</res>");

            b.push_str("<sec:CaptionInfoEx sec:type=\"");
            write_escaped(&mut b, &o.subtitle_kind);
            b.push_str("\">");
            write_escaped(&mut b, &url);
            b.push_str("</sec:CaptionInfoEx><sec:CaptionInfo sec:type=\"");
            write_escaped(&mut b, &o.subtitle_kind);
            b.push_str("\">");
            write_escaped(&mut b, &url);
            b.push_str("</sec:CaptionInfo><pv:subtitleFileUri>");
            write_escaped(&mut b, &url);
            b.push_str("</pv:subtitleFileUri><pv:subtitleFileType>");
            write_escaped(&mut b, &o.subtitle_kind);
            b.push_str("</pv:subtitleFileType>");
        }

        b.push_str("</item>");
    }

    b.push_str("</DIDL-Lite>");
    // Return owned String and avoid copying if callers pass it right into SOAP write_response.
    let out = b.clone();
    put_buf(b);
    out
}

fn artwork_profile(mime: &str) -> &'static str {
    if mime == "image/jpeg" { "JPEG_SM" } else { "" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::Resource;

    #[test]
    fn didl_includes_subtitle_and_metadata_and_jpeg_sm() {
        let objs = vec![Object {
            id: "item1".into(),
            parent_id: "0".into(),
            title: "Film".into(),
            class: "object.item.videoItem".into(),
            is_container: false,
            child_count: 0,
            date: String::new(),
            resources: vec![Resource {
                protocol_info: "http-get:*:video/mp4:*".into(),
                media_id: "item1".into(),
                size: 0,
                duration: "1:30:00".into(),
                resolution: "1920x1080".into(),
            }],
            subtitle_id: "item1".into(),
            subtitle_kind: "srt".into(),
            artwork_id: "item1".into(),
            artwork_mime: "image/jpeg".into(),
        }];
        let out = build_didl(
            &objs,
            |id| format!("http://h/media/{id}"),
            |id| format!("http://h/subtitle/{id}"),
            |id| format!("http://h/thumb/{id}"),
        );
        for want in [
            r#"duration="1:30:00""#,
            r#"resolution="1920x1080""#,
            "sec:CaptionInfoEx",
            "pv:subtitleFileUri",
            "http://h/subtitle/item1",
            "http-get:*:text/srt:*",
            "upnp:albumArtURI",
            r#"dlna:profileID="JPEG_SM""#,
            "http://h/thumb/item1",
        ] {
            assert!(out.contains(want), "missing {want} in {out}");
        }
        assert!(!out.contains("JPEG_TN"));
    }

    #[test]
    fn didl_advertises_real_png_artwork_mime() {
        let objs = vec![Object {
            id: "item1".into(),
            parent_id: "0".into(),
            title: "Film".into(),
            class: "object.item.videoItem".into(),
            is_container: false,
            child_count: 0,
            date: String::new(),
            resources: vec![],
            subtitle_id: String::new(),
            subtitle_kind: String::new(),
            artwork_id: "item1".into(),
            artwork_mime: "image/png".into(),
        }];
        let out = build_didl(
            &objs,
            |s| format!("http://h/{s}"),
            |s| format!("http://h/{s}"),
            |s| format!("http://h/{s}"),
        );
        assert!(out.contains("http-get:*:image/png:"));
        assert!(!out.contains("image/jpeg"));
        assert!(!out.contains("DLNA.ORG_PN=JPEG"));
    }

    #[test]
    fn didl_omits_subtitle_and_artwork_when_absent() {
        let objs = vec![Object {
            id: "item1".into(),
            parent_id: "0".into(),
            title: "Film".into(),
            class: "object.item.videoItem".into(),
            is_container: false,
            child_count: 0,
            date: String::new(),
            resources: vec![Resource {
                protocol_info: "http-get:*:video/mp4:*".into(),
                media_id: "item1".into(),
                size: 0,
                duration: String::new(),
                resolution: String::new(),
            }],
            subtitle_id: String::new(),
            subtitle_kind: String::new(),
            artwork_id: String::new(),
            artwork_mime: String::new(),
        }];
        let out = build_didl(
            &objs,
            |s| format!("http://h/{s}"),
            |s| format!("http://h/{s}"),
            |s| format!("http://h/{s}"),
        );
        assert!(!out.contains("CaptionInfo"));
        assert!(!out.contains("subtitle"));
        assert!(!out.contains("albumArtURI"));
    }
}
