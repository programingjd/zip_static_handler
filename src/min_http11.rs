use crate::handler::{Entry, Handler, matches_strong, matches_weak};
use crate::http::OwnedOrStatic;
use crate::http::headers::{CONTENT_ENCODING, CONTENT_LENGTH, LOCATION, Line};
use crate::http::response::StatusCode;
use min_http11_parser::error::Error;
use min_http11_parser::method::Method;
use min_http11_parser::parser::{BodyEncoding, Parser};
use min_http11_parser::request::KnownHeaders;
use std::iter::once;
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};

pub struct Accepted<'a>(&'a Entry);

static EMPTY_CONTENT: Line = Line {
    key: CONTENT_LENGTH,
    value: OwnedOrStatic::Static(b"0"),
};

/// Headers for a response without a body.
fn without_content<'a>(headers: impl Iterator<Item = &'a Line>) -> impl Iterator<Item = &'a Line> {
    headers
        .filter(|&line| !matches!(line.key, CONTENT_LENGTH | CONTENT_ENCODING))
        .chain(once(&EMPTY_CONTENT))
}

impl Handler {
    pub async fn read_request_line<'a, R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        parser: &Parser,
        reader: &mut R,
        writer: &mut W,
        buffer: &'a mut Vec<u8>,
    ) -> Option<(Method, &'a [u8])> {
        match parser.parse_request_line(reader, buffer).await {
            Err(Error::ReadTimeout) => None,
            Err(Error::UnsupportedVersion(_)) => None,
            Err(Error::UnexpectedEndOfFile) => None,
            Err(Error::RequestTooLarge) => {
                Self::write_status_line(writer, StatusCode::RequestTooLarge).await?;
                Self::write_headers(writer, self.error_headers.iter(), true).await?;
                None
            }
            Err(Error::UnknownMethod(_)) => None,
            Err(_) => {
                Self::write_status_line(writer, StatusCode::BadRequest).await?;
                Self::write_headers(writer, self.error_headers.iter(), true).await?;
                None
            }
            Ok(it) => Some(it),
        }
    }

    pub fn accept(&self, path: &str) -> Option<Accepted<'_>> {
        self.entry(path).map(Accepted)
    }

    /// Reads the headers of a HEAD or GET request, and makes sure that there's no body.
    /// Otherwise, an error response is sent, and the connection can't be reused.
    async fn read_headers<'a, R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        method: &Method,
        parser: &'a Parser,
        reader: &mut R,
        writer: &mut W,
        headers_buffer: &'a mut Vec<u8>,
        body_buffer: &mut Vec<u8>,
    ) -> Option<KnownHeaders<'a>> {
        let code = match method {
            Method::Head | Method::Get => {
                match parser.parse_headers(reader, headers_buffer).await {
                    Err(Error::ReadTimeout | Error::UnexpectedEndOfFile) => return None,
                    Err(Error::RequestTooLarge) => StatusCode::RequestTooLarge,
                    Err(_) => StatusCode::BadRequest,
                    Ok((known_headers, _)) => {
                        let empty = match parser.body_encoding(&known_headers) {
                            Ok(BodyEncoding::Identity { content_length }) => content_length == 0,
                            Ok(encoding @ BodyEncoding::Chunked) => {
                                matches!(
                                    parser.parse_body(reader, body_buffer, encoding).await,
                                    Ok([])
                                )
                            }
                            _ => false,
                        };
                        if empty {
                            return Some(known_headers);
                        }
                        StatusCode::BadRequest
                    }
                }
            }
            _ => StatusCode::BadRequest,
        };
        Self::write_status_line(writer, code).await?;
        self.write_error_headers(writer, true).await?;
        None
    }

    pub async fn handle_not_found<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        method: &Method,
        parser: &Parser,
        reader: &mut R,
        writer: &mut W,
        buffer: &mut Vec<u8>,
    ) -> Option<()> {
        // A vec doesn't allocate until something is written to it, and the body has to be empty.
        self.read_headers(method, parser, reader, writer, buffer, &mut vec![])
            .await?;
        Self::write_status_line(writer, StatusCode::NotFound).await?;
        Self::write_headers(writer, without_content(self.error_headers.iter()), false).await?;
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_path<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        method: &Method,
        accepted: Accepted<'_>,
        parser: &Parser,
        reader: &mut R,
        writer: &mut W,
        buffer1: &mut Vec<u8>,
        buffer2: &mut Vec<u8>,
    ) -> Option<()> {
        let entry = accepted.0;
        let known_headers = self
            .read_headers(method, parser, reader, writer, buffer1, buffer2)
            .await?;
        let headers = &entry.headers;
        if let Some(ref etag) = entry.etag {
            if known_headers
                .if_none_match
                .is_some_and(|it| matches_weak(it, etag))
            {
                Self::write_status_line(writer, StatusCode::NotModified).await?;
                Self::write_headers(writer, headers.iter(), false).await?;
            } else if known_headers
                .if_match
                .is_some_and(|it| !matches_strong(it, etag))
            {
                Self::write_status_line(writer, StatusCode::PreconditionFailed).await?;
                Self::write_headers(writer, without_content(headers.iter()), false).await?;
            } else if let Some(ref body) = entry.content {
                Self::write_status_line(writer, StatusCode::OK).await?;
                Self::write_headers(writer, headers.iter(), false).await?;
                if *method == Method::Get {
                    Self::write_body(writer, body).await?;
                }
            } else if headers.iter().any(|it| it.key == LOCATION) {
                Self::write_status_line(writer, StatusCode::TemporaryRedirect).await?;
                Self::write_headers(writer, headers.iter(), false).await?;
            } else {
                Self::write_status_line(writer, StatusCode::NoContent).await?;
                Self::write_headers(writer, headers.iter(), false).await?;
            }
        } else {
            Self::write_status_line(writer, StatusCode::PermanentRedirect).await?;
            Self::write_headers(writer, headers.iter(), false).await?;
        }
        Some(())
    }

    pub async fn write_status_line<T: AsyncWrite + Unpin>(
        writer: &mut T,
        code: StatusCode,
    ) -> Option<()> {
        writer
            .write_all(match code {
                StatusCode::OK => b"HTTP/1.1 200 OK\r\n",
                StatusCode::NoContent => b"HTTP/1.1 204 No Content\r\n",
                StatusCode::NotModified => b"HTTP/1.1 304 Not Modified\r\n",
                StatusCode::TemporaryRedirect => b"HTTP/1.1 307 Temporary Redirect\r\n",
                StatusCode::PermanentRedirect => b"HTTP/1.1 308 Permanent Redirect\r\n",
                StatusCode::BadRequest => b"HTTP/1.1 400 Bad Request\r\n",
                StatusCode::Unauthorized => b"HTTP/1.1 401 Unauthorized\r\n",
                StatusCode::Forbidden => b"HTTP/1.1 403 Forbidden\r\n",
                StatusCode::NotFound => b"HTTP/1.1 404 Not Found\r\n",
                StatusCode::MethodNotAllowed => b"HTTP/1.1 405 Method Not Allowed\r\n",
                StatusCode::RequestTimeout => b"HTTP/1.1 408 Request Timeout\r\n",
                StatusCode::PreconditionFailed => b"HTTP/1.1 412 Precondition Failed\r\n",
                StatusCode::RequestTooLarge => b"HTTP/1.1 413 Request Too Large\r\n",
                StatusCode::TooManyRequests => b"HTTP/1.1 429 Too Many Requests\r\n",
                StatusCode::InternalServerError => b"HTTP/1.1 500 Internal Server Error\r\n",
                StatusCode::NotImplemented => b"HTTP/1.1 501 Not Implemented\r\n",
                StatusCode::BadGateway => b"HTTP/1.1 502 Bad Gateway\r\n",
                StatusCode::ServiceUnavailable => b"HTTP/1.1 503 Service Unavailable\r\n",
                StatusCode::GatewayTimeout => b"HTTP/1.1 504 Gateway Timeout\r\n",
            })
            .await
            .ok()
    }

    pub async fn write_error_headers<T: AsyncWrite + Unpin>(
        &self,
        writer: &mut T,
        close: bool,
    ) -> Option<()> {
        Self::write_headers(writer, self.error_headers.iter(), close).await
    }

    pub async fn write_headers<T: AsyncWrite + Unpin>(
        writer: &mut T,
        headers: impl Iterator<Item = &Line>,
        close: bool,
    ) -> Option<()> {
        for line in headers {
            writer.write_all(line.key).await.ok()?;
            writer.write_all(b": ").await.ok()?;
            writer.write_all(line.value.as_ref()).await.ok()?;
            writer.write_all(b"\r\n").await.ok()?;
        }
        if close {
            writer.write_all(b"connection: close\r\n\r\n").await.ok()
        } else {
            writer
                .write_all(b"connection: keep-alive\r\n\r\n")
                .await
                .ok()
        }
    }

    pub async fn write_body<T: AsyncWrite + Unpin>(
        writer: &mut T,
        body: impl AsRef<[u8]>,
    ) -> Option<()> {
        writer.write_all(body.as_ref()).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_zip::zip;
    use tokio::io::{AsyncReadExt, BufReader, duplex, split};

    const OK: &str = "GET /a.png HTTP/1.1\r\n\r\n";

    /// Sends all the requests at once, and returns the responses.
    async fn responses(requests: &str) -> String {
        let handler = Handler::builder()
            .with_zip(zip(&[("a.png", b"content")]))
            .try_build()
            .unwrap();
        let parser = Parser::default();
        let (mut client, server) = duplex(65_536);
        client.write_all(requests.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        let (reader, mut writer) = split(server);
        let mut reader = BufReader::new(reader);
        let (mut buffer1, mut buffer2, mut buffer3) = (vec![], vec![], vec![]);
        while let Some((method, path)) = handler
            .read_request_line(&parser, &mut reader, &mut writer, &mut buffer1)
            .await
        {
            let path = String::from_utf8_lossy(path);
            if if let Some(accepted) = handler.accept(&path) {
                handler
                    .handle_path(
                        &method,
                        accepted,
                        &parser,
                        &mut reader,
                        &mut writer,
                        &mut buffer2,
                        &mut buffer3,
                    )
                    .await
            } else {
                handler
                    .handle_not_found(&method, &parser, &mut reader, &mut writer, &mut buffer2)
                    .await
            }
            .is_none()
            {
                break;
            }
        }
        writer.shutdown().await.unwrap();
        drop((reader, writer));
        let mut responses = String::new();
        client.read_to_string(&mut responses).await.unwrap();
        responses
    }

    fn status_codes(responses: &str) -> Vec<&str> {
        responses
            .match_indices("HTTP/1.1 ")
            .map(|(i, _)| &responses[i + 9..i + 12])
            .collect()
    }

    #[tokio::test]
    async fn get() {
        let responses = responses(&OK.repeat(2)).await;
        assert_eq!(status_codes(&responses), ["200", "200"]);
        assert!(responses.contains("connection: keep-alive\r\n\r\ncontent"));
        assert!(responses.ends_with("content"));
    }

    #[tokio::test]
    async fn unexpected_body() {
        for path in ["a.png", "missing"] {
            for body in [
                "content-length: 5\r\n\r\nhello",
                "content-length: a\r\n\r\n",
                "transfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                "transfer-encoding: gzip\r\n\r\n",
            ] {
                let responses = responses(&format!("GET /{path} HTTP/1.1\r\n{body}{OK}")).await;
                assert_eq!(status_codes(&responses), ["400"], "{path} {body}");
                assert!(responses.contains("connection: close\r\n"));
            }
            let responses = responses(&format!(
                "GET /{path} HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n{OK}"
            ))
            .await;
            assert_eq!(status_codes(&responses).last(), Some(&"200"));
        }
    }

    #[tokio::test]
    async fn precondition_failed() {
        let responses = responses(&format!(
            "GET /a.png HTTP/1.1\r\nif-match: \"other\"\r\n\r\n{OK}"
        ))
        .await;
        assert_eq!(status_codes(&responses), ["412", "200"]);
        let (first, _) = responses.split_once("\r\n\r\n").unwrap();
        assert_eq!(first.matches("content-length").count(), 1);
        assert!(first.contains("content-length: 0\r\n"));
    }

    #[tokio::test]
    async fn not_modified() {
        let etag = format!("{:x}", crc32fast::hash(b"content"));
        let responses = responses(&format!(
            "GET /a.png HTTP/1.1\r\nif-none-match: \"a\", W/\"{etag}\"\r\n\r\n{OK}"
        ))
        .await;
        assert_eq!(status_codes(&responses), ["304", "200"]);
        assert_eq!(responses.matches("\r\n\r\ncontent").count(), 1);
    }

    #[tokio::test]
    async fn not_found() {
        let responses = responses(&format!("GET /missing HTTP/1.1\r\n\r\n{OK}")).await;
        assert_eq!(status_codes(&responses), ["404", "200"]);
        let (first, _) = responses.split_once("\r\n\r\n").unwrap();
        assert_eq!(first.matches("content-length").count(), 1);
        assert!(first.contains("content-length: 0\r\n"));
        assert!(first.contains("connection: keep-alive"));
    }

    #[tokio::test]
    async fn connection_closed_in_headers() {
        assert_eq!(responses("GET /a.png HTTP/1.1\r\nhost: a").await, "");
    }
}
