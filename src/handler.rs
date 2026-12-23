use crate::compression::{brotli_decompressed_crc32, compress_brotli, decompress_entry};
use crate::errors::Result;
use crate::http::headers::{
    CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, ETAG, IF_MATCH, IF_NONE_MATCH, LOCATION, Line,
};
use crate::http::method;
use crate::http::request::Request;
use crate::http::response::StatusCode;
use crate::path::{extension, filename, path, percent_decode, route};
use bytes::Bytes;
use std::collections::HashMap;
use std::io::Cursor;
use tracing::{debug, trace};
use zip_structs::zip_central_directory::ZipCDEntry;
use zip_structs::zip_local_file_header::ZipLocalFileHeader;

pub struct Handler {
    pub(crate) paths: HashMap<String, Entry>,
    pub(crate) error_headers: &'static [Line],
}

impl Handler {
    /// Returns the entry for the path of a request (percent-encoded, without the query).
    pub fn entry(&self, path: &str) -> Option<&Entry> {
        self.paths.get(percent_decode(path).as_ref())
    }
    pub fn handle<Resp, Req: Request<Resp>>(&self, request: Req) -> Resp {
        if let Some(value) = request.first_header_value(CONTENT_LENGTH)
            && value != b"0"
        {
            return request.response(StatusCode::BadRequest, self.error_headers.iter(), None);
        }
        let is_get = match request.method() {
            method::GET => true,
            method::HEAD => false,
            _ => {
                return request.response(
                    StatusCode::MethodNotAllowed,
                    self.error_headers.iter(),
                    None,
                );
            }
        };
        let path = String::from_utf8_lossy(request.path());
        if let Some(file) = self.entry(path.as_ref()) {
            let headers = &file.headers;
            if let Some(ref etag) = file.etag {
                if request
                    .first_header_value(IF_NONE_MATCH)
                    .is_some_and(|it| matches_weak(it, etag))
                {
                    request.response(
                        StatusCode::NotModified,
                        headers
                            .iter()
                            .filter(|&line| !matches!(line.key, CONTENT_LENGTH | CONTENT_ENCODING)),
                        None,
                    )
                } else if request
                    .first_header_value(IF_MATCH)
                    .is_some_and(|it| !matches_strong(it, etag))
                {
                    request.response(
                        StatusCode::PreconditionFailed,
                        headers
                            .iter()
                            .filter(|&line| !matches!(line.key, CONTENT_LENGTH | CONTENT_ENCODING)),
                        None,
                    )
                } else if let Some(ref body) = file.content {
                    request.response(
                        StatusCode::OK,
                        headers.iter(),
                        if is_get { Some(body.clone()) } else { None },
                    )
                } else if headers.iter().any(|it| it.key == LOCATION) {
                    request.response(StatusCode::TemporaryRedirect, headers.iter(), None)
                } else {
                    request.response(
                        StatusCode::NoContent,
                        headers
                            .iter()
                            .filter(|&line| !matches!(line.key, CONTENT_LENGTH | CONTENT_ENCODING)),
                        None,
                    )
                }
            } else {
                request.response(StatusCode::PermanentRedirect, headers.iter(), None)
            }
        } else {
            request.response(StatusCode::NotFound, self.error_headers.iter(), None)
        }
    }
}

/// If-None-Match comparison: proxies that transform the content make the etag weak (`W/"..."`).
pub(crate) fn matches_weak(header: &[u8], etag: &str) -> bool {
    any_etag(header, |it| {
        it.strip_prefix(b"W/").unwrap_or(it) == etag.as_bytes()
    })
}

/// If-Match comparison: a weak etag never matches.
pub(crate) fn matches_strong(header: &[u8], etag: &str) -> bool {
    any_etag(header, |it| it == etag.as_bytes())
}

fn any_etag(header: &[u8], matches: impl Fn(&[u8]) -> bool) -> bool {
    header
        .split(|&b| b == b',')
        .map(|it| it.trim_ascii())
        .any(|it| it == b"*" || matches(it))
}

pub struct Entry {
    pub headers: Vec<Line>,
    pub content: Option<Bytes>,
    /// Value of the etag header, including the quotes.
    pub etag: Option<String>,
}

pub trait HeaderSelector {
    fn headers_for_extension(
        &self,
        filename: &str,
        extension: &str,
    ) -> Option<HeadersAndCompression>;
    fn error_headers(&self) -> &'static [Line];
}

pub struct HeadersAndCompression {
    pub headers: Vec<Line>,
    pub compressible: bool,
    pub redirection: bool,
}

pub(crate) fn build_entry(
    cursor: &mut Cursor<&[u8]>,
    zip_prefix: &str,
    path_prefix: &str,
    entry: &ZipCDEntry,
    entries: &[ZipCDEntry],
    header_selector: &dyn HeaderSelector,
    previous: Option<&Handler>,
) -> Result<Option<(String, Entry)>> {
    let name = String::from_utf8(entry.file_name_raw.clone())?;
    trace!(entry_name = name);
    if !name.starts_with(zip_prefix) {
        trace!("entry skipped (doesn't start with zip prefix)");
        return Ok(None);
    }
    let filename = filename(&name);
    if filename.starts_with('.') || name.starts_with('.') || name.contains("/.") {
        trace!("entry skipped");
        return Ok(None);
    }
    let extension = extension(filename);
    if extension == "br" {
        return Ok(None);
    };
    trace!(extension = extension);
    if let Some(HeadersAndCompression {
        mut headers,
        compressible,
        redirection,
    }) = header_selector.headers_for_extension(filename, extension)
    {
        let path = path(zip_prefix, &name);
        debug!(unprefixed_path = path);
        let zip_file_header = ZipLocalFileHeader::from_central_directory(cursor, entry)?;
        let crc32 = entry.crc32;
        let etag = if headers.iter().any(|it| it.key == CACHE_CONTROL) {
            let etag = format!("\"{crc32:x}\"");
            trace!(etag = etag.as_str());
            headers.push(Line::with_owned_value(ETAG, etag.as_bytes().to_vec()));
            Some(etag)
        } else {
            None
        };
        let content = Some(if compressible {
            let compressed_name = format!("{name}.br");
            let compressed_name_raw = compressed_name.as_bytes();
            if let Some(entry) = entries.iter().find_map(|entry| {
                if entry.file_name_raw == compressed_name_raw {
                    let zip_file_header =
                        ZipLocalFileHeader::from_central_directory(cursor, entry).ok()?;
                    let decompressed = decompress_entry(zip_file_header, entry.crc32).ok()?;
                    if let Some(uncompressed_crc32) =
                        brotli_decompressed_crc32(decompressed.as_ref())
                    {
                        if uncompressed_crc32 == crc32 {
                            Some(decompressed)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }) {
                entry
            } else if let Some(content) = previous.and_then(|it| {
                it.paths
                    .get(&route(path_prefix, &path))
                    .filter(|&entry| {
                        entry.etag.is_some()
                            && entry.etag == etag
                            && entry.headers.iter().any(|it| it.key == CONTENT_ENCODING)
                    })
                    .and_then(|entry| entry.content.clone())
            }) {
                trace!("{path} is unchanged", path = path);
                content
            } else {
                debug!("brotli {path}", path = path);
                let compressed_size = zip_file_header.compressed_size as usize;
                Bytes::from(compress_brotli(
                    decompress_entry(zip_file_header, crc32)?.as_ref(),
                    compressed_size,
                ))
            }
        } else {
            decompress_entry(zip_file_header, crc32)?
        });
        if let Some(content) = content {
            if redirection {
                headers.push(Line::with_slice_value(CONTENT_LENGTH, b"0"));
                let end = content
                    .iter()
                    .position(|&b| b.is_ascii_whitespace())
                    .unwrap_or(content.len());
                headers.push(Line::with_owned_value(LOCATION, content[..end].into()));
                Ok(Some((
                    path,
                    Entry {
                        headers,
                        content: None,
                        etag,
                    },
                )))
            } else {
                headers.push(Line::with_owned_value(
                    CONTENT_LENGTH,
                    format!("{}", content.len()).into_bytes(),
                ));
                if compressible {
                    headers.push(Line::with_array_ref_value(CONTENT_ENCODING, b"br"));
                }
                Ok(Some((
                    path,
                    Entry {
                        headers,
                        content: Some(content),
                        etag,
                    },
                )))
            }
        } else {
            Ok(None)
        }
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::zip_download_commit_url;
    use crate::http::headers::CONTENT_TYPE;
    use crate::test_zip::zip;
    use reqwest::blocking::Client;
    use test_tracing::test;

    const COMMIT_HASH: &str = "cf874829749d85c92eeeabae44ed8050864f400f";

    fn download(url: &str) -> Vec<u8> {
        debug!(url = url);
        let response = Client::default()
            .get(url)
            .send()
            .expect(&format!("failed to download {url}"));
        if !response.status().is_success() {
            panic!("failed to download {url} ({})", response.status().as_str());
        }
        response.bytes().unwrap().to_vec()
    }

    #[test]
    fn from_github() {
        let zip = download(&zip_download_commit_url(
            "programingjd",
            "about.programingjd.me",
            COMMIT_HASH,
        ));
        let handler = Handler::builder()
            .with_zip_prefix(&format!("about.programingjd.me-{COMMIT_HASH}/"))
            .with_zip(zip)
            .try_build();
        assert!(handler.is_ok());
        let handler = handler.unwrap();
        let favicon = handler.paths.get("/favicon.png");
        assert!(favicon.is_some());
        let favicon = favicon.unwrap();
        assert_eq!(
            favicon
                .headers
                .iter()
                .find_map(|ref line| if line.key == CONTENT_TYPE {
                    Some(line.value.as_ref())
                } else {
                    None
                }),
            Some(b"image/png".as_slice())
        );
        assert!(handler.paths.get("/.idea/modules.xml").is_none());
        assert!(handler.paths.get("/").is_some());
        assert!(handler.paths.get("/").unwrap().etag.is_some());
        assert!(handler.paths.get("/index.html").is_none());
        assert!(handler.paths.get("/about").is_some());
        assert!(handler.paths.get("/about").unwrap().content.is_none());
        assert!(handler.paths.get("/about").unwrap().etag.is_none());
        assert!(
            handler
                .paths
                .get("/about")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert!(
            handler
                .paths
                .get("/about")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert_eq!(
            handler
                .paths
                .get("/about")
                .unwrap()
                .headers
                .iter()
                .find(|it| it.key == LOCATION)
                .unwrap()
                .value
                .as_ref(),
            b"."
        );
        assert!(handler.paths.get("/profile.jpg").is_some());
        assert!(handler.paths.get("/profile.jpg").unwrap().content.is_none());
        assert!(handler.paths.get("/profile.jpg").unwrap().etag.is_some());
        assert!(
            handler
                .paths
                .get("/profile.jpg")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert_eq!(
            handler
                .paths
                .get("/profile.jpg")
                .unwrap()
                .headers
                .iter()
                .find(|it| it.key == LOCATION)
                .unwrap()
                .value
                .as_ref(),
            b"profile_512.jpg"
        );
        assert!(handler.paths.get("/about/").is_some());
        assert!(handler.paths.get("/about/").unwrap().content.is_none());
        assert!(handler.paths.get("/about/").unwrap().etag.is_none());
        assert!(
            handler
                .paths
                .get("/about/")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert_eq!(
            handler
                .paths
                .get("/about/")
                .unwrap()
                .headers
                .iter()
                .find(|it| it.key == LOCATION)
                .unwrap()
                .value
                .as_ref(),
            b"/about"
        );
    }

    #[test]
    fn from_github_with_prefix() {
        let zip = download(&zip_download_commit_url(
            "programingjd",
            "about.programingjd.me",
            COMMIT_HASH,
        ));
        let handler = Handler::builder()
            .with_zip_prefix(&format!("about.programingjd.me-{COMMIT_HASH}/"))
            .with_zip(zip)
            .with_root_prefix("test/")
            .try_build();
        assert!(handler.is_ok());
        let handler = handler.unwrap();
        let favicon = handler.paths.get("/test/favicon.png");
        assert!(favicon.is_some());
        let favicon = favicon.unwrap();
        assert_eq!(
            favicon
                .headers
                .iter()
                .find_map(|ref line| if line.key == CONTENT_TYPE {
                    Some(line.value.as_ref())
                } else {
                    None
                }),
            Some(b"image/png".as_slice())
        );
        assert!(handler.paths.get("/.idea/modules.xml").is_none());
        assert!(handler.paths.get("/").is_none());
        assert!(handler.paths.get("/index.html").is_none());
        assert!(handler.paths.get("/test/.idea/modules.xml").is_none());
        assert!(handler.paths.get("/test/index.html").is_none());
        assert!(handler.paths.get("/test/").is_some());
        assert!(handler.paths.get("/test/").unwrap().content.is_none());
        assert!(handler.paths.get("/test/").unwrap().etag.is_none());
        assert!(
            handler
                .paths
                .get("/test/")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert_eq!(
            handler
                .paths
                .get("/test/")
                .unwrap()
                .headers
                .iter()
                .find(|it| it.key == LOCATION)
                .unwrap()
                .value
                .as_ref(),
            b"/test"
        );
        assert!(handler.paths.get("/test").is_some());
        assert!(handler.paths.get("/test").unwrap().etag.is_some());
        assert!(handler.paths.get("/test/about").is_some());
        assert!(handler.paths.get("/test/about").unwrap().content.is_none());
        assert!(handler.paths.get("/test/about").unwrap().etag.is_none());
        assert!(
            handler
                .paths
                .get("/test/about")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert_eq!(
            handler
                .paths
                .get("/test/about")
                .unwrap()
                .headers
                .iter()
                .find(|it| it.key == LOCATION)
                .unwrap()
                .value
                .as_ref(),
            b"."
        );
        assert!(handler.paths.get("/test/profile.jpg").is_some());
        assert!(
            handler
                .paths
                .get("/test/profile.jpg")
                .unwrap()
                .content
                .is_none()
        );
        assert!(
            handler
                .paths
                .get("/test/profile.jpg")
                .unwrap()
                .etag
                .is_some()
        );
        assert!(
            handler
                .paths
                .get("/test/profile.jpg")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert_eq!(
            handler
                .paths
                .get("/test/profile.jpg")
                .unwrap()
                .headers
                .iter()
                .find(|it| it.key == LOCATION)
                .unwrap()
                .value
                .as_ref(),
            b"profile_512.jpg"
        );
        assert!(handler.paths.get("/test/about/").is_some());
        assert!(handler.paths.get("/test/about/").unwrap().content.is_none());
        assert!(handler.paths.get("/test/about/").unwrap().etag.is_none());
        assert!(
            handler
                .paths
                .get("/test/about/")
                .unwrap()
                .headers
                .iter()
                .any(|it| it.key == LOCATION)
        );
        assert_eq!(
            handler
                .paths
                .get("/test/about/")
                .unwrap()
                .headers
                .iter()
                .find(|it| it.key == LOCATION)
                .unwrap()
                .value
                .as_ref(),
            b"/test/about"
        );
    }

    fn header<'a>(entry: &'a Entry, key: &[u8]) -> Option<&'a [u8]> {
        entry
            .headers
            .iter()
            .find(|it| it.key == key)
            .map(|it| it.value.as_ref())
    }

    #[test]
    fn diff() {
        let files = |css| {
            zip(&[
                ("site/index.html", b"index"),
                ("site/about.html", b"about"),
                ("site/style.css", css),
                ("site/a.png", b"png"),
            ])
        };
        for prefix in ["", "prefix"] {
            let build = |css, previous: &Handler| {
                Handler::builder()
                    .with_zip_prefix("site/")
                    .with_root_prefix(prefix)
                    .with_zip(files(css))
                    .with_diff(previous)
                    .try_build()
                    .unwrap()
            };
            let empty = Handler::builder().with_zip(zip(&[])).try_build().unwrap();
            let first = build(b"a{}", &empty);
            let second = build(b"b{}", &first);
            assert_eq!(first.paths.len(), second.paths.len());
            let mut compressible = 0;
            for (path, entry) in &second.paths {
                let previous = &first.paths[path];
                if header(entry, CONTENT_ENCODING).is_none() {
                    continue;
                }
                compressible += 1;
                let (content, previous_content) = (
                    entry.content.as_ref().unwrap(),
                    previous.content.as_ref().unwrap(),
                );
                if path.ends_with("style.css") {
                    assert_ne!(entry.etag, previous.etag);
                    assert_ne!(content, previous_content);
                } else {
                    // Shared, not compressed again
                    assert_eq!(content.as_ptr(), previous_content.as_ptr(), "{path}");
                }
            }
            assert_eq!(compressible, 3);
        }
    }

    #[test]
    fn diff_not_compressed_before() {
        struct Uncompressed;
        impl HeaderSelector for Uncompressed {
            fn headers_for_extension(
                &self,
                filename: &str,
                extension: &str,
            ) -> Option<HeadersAndCompression> {
                crate::types::headers_for_type(filename, extension).map(|it| {
                    HeadersAndCompression {
                        compressible: false,
                        ..it
                    }
                })
            }
            fn error_headers(&self) -> &'static [Line] {
                &[]
            }
        }
        let zip = zip(&[("a.txt", b"text")]);
        let previous = Handler::builder()
            .with_custom_header_selector(&Uncompressed)
            .with_zip(zip.as_slice())
            .try_build()
            .unwrap();
        assert_eq!(
            previous.paths["/a.txt"].content.as_deref(),
            Some(&b"text"[..])
        );
        let handler = Handler::builder()
            .with_zip(zip.as_slice())
            .with_diff(&previous)
            .try_build()
            .unwrap();
        assert_ne!(
            handler.paths["/a.txt"].content.as_deref(),
            Some(&b"text"[..])
        );
    }

    #[test]
    fn corrupted() {
        for deflate in [false, true] {
            for name in ["a.png", "a.txt"] {
                let build = |zip| Handler::builder().with_zip(zip).try_build().map(|_| ());
                let zip = crate::test_zip::zip_with_method(&[(name, b"content")], deflate);
                assert!(build(zip.clone()).is_ok());
                let position = zip.windows(7).position(|it| it == b"content").unwrap();
                let mut bad = zip.clone();
                bad[position] ^= 1;
                assert!(build(bad).is_err());
                if deflate {
                    // Invalid block type
                    let mut bad = zip;
                    bad[position - 5] = 0xff;
                    assert!(build(bad).is_err());
                }
            }
        }
    }

    #[test]
    fn encoded_paths() {
        let handler = Handler::builder()
            .with_zip(zip(&[
                ("Dry Brush.zip", b"zip"),
                ("caf\u{e9}.html", b"html"),
            ]))
            .try_build()
            .unwrap();
        assert!(handler.entry("/Dry%20Brush.zip").is_some());
        assert!(handler.entry("/caf%C3%A9").is_some());
        assert_eq!(
            header(handler.entry("/caf%c3%a9/").unwrap(), LOCATION),
            Some(b"/caf%C3%A9".as_slice())
        );
        assert!(handler.entry("/Dry%2").is_none());
    }

    #[test]
    fn etags() {
        let etag = "\"8c829100\"";
        for header in [
            "\"8c829100\"",
            "W/\"8c829100\"",
            "\"a\", W/\"8c829100\"",
            "\"8c829100\",\"a\"",
            "*",
        ] {
            assert!(matches_weak(header.as_bytes(), etag), "{header}");
        }
        for header in ["", "8c829100", "\"8c82910\"", "W/", "\"a\", \"b\""] {
            assert!(!matches_weak(header.as_bytes(), etag), "{header}");
        }
        assert!(matches_strong(b"\"a\", \"8c829100\"", etag));
        assert!(matches_strong(b"*", etag));
        assert!(!matches_strong(b"W/\"8c829100\"", etag));

        let handler = Handler::builder()
            .with_zip(zip(&[("a.txt", b"text")]))
            .try_build()
            .unwrap();
        let entry = handler.entry("/a.txt").unwrap();
        let etag = format!("\"{:x}\"", crc32fast::hash(b"text"));
        assert_eq!(header(entry, ETAG), Some(etag.as_bytes()));
        assert_eq!(entry.etag, Some(etag));
    }
}
