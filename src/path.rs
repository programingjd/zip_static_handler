use std::borrow::Cow;

pub(crate) fn path(zip_prefix: &str, name: &str) -> String {
    let name = &name[zip_prefix.len()..];
    let start = name.find(|c| c != '.' && c != '/').unwrap_or(0);
    if name.ends_with(".html") {
        if &name[start..] == "index.html" {
            "/".to_string()
        } else {
            format!("/{}/", &name[start..name.len() - 5])
        }
    } else if name.ends_with(".307") || name.ends_with(".308") {
        format!("/{}/", &name[start..name.len() - 4])
    } else {
        format!("/{}", &name[start..])
    }
}

/// Returns the path that an entry is served at. There's no trailing slash, except for the root when
/// there's no prefix.
pub(crate) fn route(path_prefix: &str, path: &str) -> String {
    match path.strip_suffix('/') {
        Some(path) if !path.is_empty() || !path_prefix.is_empty() => format!("{path_prefix}{path}"),
        _ => format!("{path_prefix}{path}"),
    }
}

/// Decodes the path of a request. The path is returned unchanged if it isn't properly encoded.
pub(crate) fn percent_decode(path: &str) -> Cow<'_, str> {
    fn decode(path: &str) -> Option<String> {
        let mut decoded = Vec::with_capacity(path.len());
        let mut bytes = path.bytes();
        while let Some(byte) = bytes.next() {
            decoded.push(if byte == b'%' {
                let mut digit = || (bytes.next()? as char).to_digit(16);
                (digit()? * 16 + digit()?) as u8
            } else {
                byte
            });
        }
        String::from_utf8(decoded).ok()
    }
    if path.contains('%') {
        decode(path).map_or(Cow::Borrowed(path), Cow::Owned)
    } else {
        Cow::Borrowed(path)
    }
}

/// Encodes a path for the location header.
pub(crate) fn percent_encode(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub(crate) fn filename(name: &str) -> &str {
    let byte_position = name.rfind('/').map(|it| it + 1).unwrap_or(0);
    &name[byte_position..]
}

pub(crate) fn extension(filename: &str) -> &str {
    let byte_position = filename.rfind('.').map(|it| it + 1).unwrap_or(0);
    &filename[byte_position..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_with_prefix() {
        let prefix = "/prefix";
        assert_eq!(path(prefix, "/prefix/index.html"), "/");
        assert_eq!(path(prefix, "/prefix/a/b"), "/a/b");
        assert_eq!(path(prefix, "/prefix/a/b.html"), "/a/b/");
        assert_eq!(path(prefix, "/prefix/a/b/"), "/a/b/");
        assert_eq!(path(prefix, "/prefix/a/b/c.jpg"), "/a/b/c.jpg");
        let prefix = "/prefix/";
        assert_eq!(path(prefix, "/prefix/index.html"), "/");
        assert_eq!(path(prefix, "/prefix/a/b"), "/a/b");
        assert_eq!(path(prefix, "/prefix/a/b.html"), "/a/b/");
        assert_eq!(path(prefix, "/prefix/a/b/"), "/a/b/");
        assert_eq!(path(prefix, "/prefix/a/b/c.jpg"), "/a/b/c.jpg");
    }

    #[test]
    fn route_trailing_slash() {
        assert_eq!(route("", "/"), "/");
        assert_eq!(route("", "/a/"), "/a");
        assert_eq!(route("", "/a.jpg"), "/a.jpg");
        assert_eq!(route("/prefix", "/"), "/prefix");
        assert_eq!(route("/prefix", "/a/"), "/prefix/a");
        assert_eq!(route("/prefix", "/a.jpg"), "/prefix/a.jpg");
    }

    #[test]
    fn percent_encoding() {
        assert_eq!(percent_decode("/a%20b%C3%a9.txt"), "/a b\u{e9}.txt");
        assert_eq!(percent_decode("/100%25"), "/100%");
        // Not properly encoded, or not utf-8
        for path in ["/a", "/a%", "/a%2", "/a%zz", "/a%+1", "/%ff"] {
            assert_eq!(percent_decode(path), path);
        }
        assert_eq!(percent_encode("/a b\u{e9}?%.txt"), "/a%20b%C3%A9%3F%25.txt");
        assert_eq!(percent_encode("/a/b-c_1.txt"), "/a/b-c_1.txt");
    }

    #[test]
    fn path_no_prefix() {
        assert_eq!(path("", "/index.html"), "/");
        assert_eq!(path("", "/a/b"), "/a/b");
        assert_eq!(path("", "/a/b.html"), "/a/b/");
        assert_eq!(path("", "/a/b/"), "/a/b/");
        assert_eq!(path("", "/a/b/c.jpg"), "/a/b/c.jpg");
        assert_eq!(path("", "index.html"), "/");
        assert_eq!(path("", "a/b"), "/a/b");
        assert_eq!(path("", "a/b.html"), "/a/b/");
        assert_eq!(path("", "a/b/"), "/a/b/");
        assert_eq!(path("", "a/b/c.jpg"), "/a/b/c.jpg");
    }
}
