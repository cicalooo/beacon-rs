use std::sync::atomic::{AtomicU32, Ordering};

use axum::body::Body;
use axum::http::Response;

use crate::content::Page;
use crate::library::backend::Backend;
use crate::logging::Logger;
use crate::upnp::SERVICE_CONTENT_DIRECTORY;
use crate::upnp::didl::build_didl;
use crate::upnp::soap::{parse_action, parse_action_args, write_fault, write_response};

const MAX_PAGE_SIZE: i64 = 500;

pub struct ContentDirectory {
    backend: Backend,
    log: Logger,
    system_update_id: AtomicU32,
}

impl ContentDirectory {
    pub fn new(backend: Backend, log: Logger) -> Self {
        Self {
            backend,
            log,
            system_update_id: AtomicU32::new(1),
        }
    }

    pub fn bump_update_id(&self) -> u32 {
        self.system_update_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn handle_control(
        &self,
        soap_action: &str,
        body: &[u8],
        res_url: impl Fn(&str) -> String,
        sub_url: impl Fn(&str) -> String,
        art_url: impl Fn(&str) -> String,
    ) -> Response<Body> {
        let (_, action) = parse_action(soap_action);
        match action {
            "Browse" => self.browse(body, res_url, sub_url, art_url),
            "Search" => self.search(body, res_url, sub_url, art_url),
            "GetSystemUpdateID" => {
                let id = self.system_update_id.load(Ordering::Relaxed).to_string();
                write_response(SERVICE_CONTENT_DIRECTORY, action, &[("Id", &id)])
            }
            "GetSortCapabilities" => write_response(
                SERVICE_CONTENT_DIRECTORY,
                action,
                &[("SortCaps", "dc:title")],
            ),
            "GetSearchCapabilities" => write_response(
                SERVICE_CONTENT_DIRECTORY,
                action,
                &[("SearchCaps", "dc:title,upnp:class")],
            ),
            _ => write_fault(401, "Invalid Action"),
        }
    }

    fn browse(
        &self,
        body: &[u8],
        res_url: impl Fn(&str) -> String,
        sub_url: impl Fn(&str) -> String,
        art_url: impl Fn(&str) -> String,
    ) -> Response<Body> {
        let args = match parse_action_args(body) {
            Ok(a) => a,
            Err(_) => return write_fault(402, "Invalid Args"),
        };
        let object_id = arg(&args, "ObjectID");
        let browse_flag = arg(&args, "BrowseFlag");
        let start: i64 = arg(&args, "StartingIndex").parse().unwrap_or(0);
        let req_count: i64 = arg(&args, "RequestedCount").parse().unwrap_or(0);
        let sort_criteria = arg(&args, "SortCriteria");
        let update_id = self.system_update_id.load(Ordering::Relaxed).to_string();

        match browse_flag {
            "BrowseMetadata" => match self.backend.object(object_id) {
                Ok(obj) => {
                    let didl = build_didl(&[obj], res_url, sub_url, art_url);
                    write_response(
                        SERVICE_CONTENT_DIRECTORY,
                        "Browse",
                        &[
                            ("Result", &didl),
                            ("NumberReturned", "1"),
                            ("TotalMatches", "1"),
                            ("UpdateID", &update_id),
                        ],
                    )
                }
                Err(e) => {
                    self.log.warn(
                        "browse metadata failed",
                        &[("object", &object_id), ("err", &e)],
                    );
                    write_fault(701, "No such object")
                }
            },
            "BrowseDirectChildren" => {
                let page = page_for(start, req_count, sort_criteria);
                match self.backend.children(object_id, page) {
                    Ok((children, total)) => {
                        let returned = children.len().to_string();
                        let total_s = total.to_string();
                        let didl = build_didl(&children, res_url, sub_url, art_url);
                        write_response(
                            SERVICE_CONTENT_DIRECTORY,
                            "Browse",
                            &[
                                ("Result", &didl),
                                ("NumberReturned", &returned),
                                ("TotalMatches", &total_s),
                                ("UpdateID", &update_id),
                            ],
                        )
                    }
                    Err(e) => {
                        self.log.warn(
                            "browse children failed",
                            &[("object", &object_id), ("err", &e)],
                        );
                        write_fault(701, "No such object")
                    }
                }
            }
            _ => write_fault(402, "Invalid Args"),
        }
    }

    fn search(
        &self,
        body: &[u8],
        res_url: impl Fn(&str) -> String,
        sub_url: impl Fn(&str) -> String,
        art_url: impl Fn(&str) -> String,
    ) -> Response<Body> {
        let args = match parse_action_args(body) {
            Ok(a) => a,
            Err(_) => return write_fault(402, "Invalid Args"),
        };
        let criteria = arg(&args, "SearchCriteria");
        let start: i64 = arg(&args, "StartingIndex").parse().unwrap_or(0);
        let req_count: i64 = arg(&args, "RequestedCount").parse().unwrap_or(0);
        let sort_criteria = arg(&args, "SortCriteria");
        let page = page_for(start, req_count, sort_criteria);
        let (title_sub, class_prefix) = parse_search_criteria(criteria);
        let update_id = self.system_update_id.load(Ordering::Relaxed).to_string();

        match self
            .backend
            .search(title_sub.as_deref(), class_prefix.as_deref(), page)
        {
            Ok((items, total)) => {
                let returned = items.len().to_string();
                let total_s = total.to_string();
                let didl = build_didl(&items, res_url, sub_url, art_url);
                write_response(
                    SERVICE_CONTENT_DIRECTORY,
                    "Search",
                    &[
                        ("Result", &didl),
                        ("NumberReturned", &returned),
                        ("TotalMatches", &total_s),
                        ("UpdateID", &update_id),
                    ],
                )
            }
            Err(e) => {
                self.log
                    .warn("search failed", &[("criteria", &criteria), ("err", &e)]);
                write_fault(501, "Action Failed")
            }
        }
    }
}

fn arg<'a>(args: &'a [(String, String)], name: &str) -> &'a str {
    args.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

fn page_for(start: i64, req_count: i64, sort_criteria: &str) -> Page {
    let limit = if req_count <= 0 || req_count > MAX_PAGE_SIZE {
        MAX_PAGE_SIZE
    } else {
        req_count
    };
    Page {
        offset: start.max(0),
        limit,
        desc: sort_descending(sort_criteria),
    }
}

fn sort_descending(criteria: &str) -> bool {
    for c in criteria.split(',') {
        let c = c.trim();
        if c.trim_start_matches('-')
            .trim_start_matches('+')
            .eq_ignore_ascii_case("dc:title")
        {
            return c.starts_with('-');
        }
    }
    false
}

/// Extracts `dc:title contains "..."` and `upnp:class derivedfrom "..."` from UPnP SearchCriteria.
fn parse_search_criteria(criteria: &str) -> (Option<String>, Option<String>) {
    let s = criteria.trim();
    if s.is_empty() || s == "*" {
        return (None, None);
    }
    let title = extract_quoted_rhs(s, "dc:title", "contains");
    let class = extract_quoted_rhs(s, "upnp:class", "derivedfrom");
    (title, class)
}

fn extract_quoted_rhs(criteria: &str, field: &str, op: &str) -> Option<String> {
    let low = criteria.to_ascii_lowercase();
    let f_idx = low.find(field)?;
    let after_field = &low[f_idx + field.len()..];
    let after_field_orig = &criteria[f_idx + field.len()..];
    let op_idx = after_field.find(op)?;
    let after_op = after_field_orig[op_idx + op.len()..].trim_start();
    let rest = after_op.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}
