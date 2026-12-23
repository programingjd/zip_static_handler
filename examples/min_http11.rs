use min_http11_parser::error::Error;
use min_http11_parser::method::Method;
use min_http11_parser::parser::Parser;
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{
    copy, sink, split, AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
};
use tokio::net::TcpListener;
use tokio::time::timeout;
use zip_static_handler::github::zip_download_branch_url;
use zip_static_handler::handler::Handler;
use zip_static_handler::http::response::StatusCode;
use zip_static_handler::types::DEFAULT_HEADERS;

#[tokio::main]
async fn main() {
    let zip = download(&zip_download_branch_url(
        "programingjd",
        "about.programingjd.me",
        "main",
    ))
    .await
    .expect("failed to download zip");
    let handler = Arc::new(
        Handler::builder()
            .with_zip_prefix("about.programingjd.me-main/")
            .with_zip(zip)
            .try_build()
            .expect("failed to parse zip"),
    );
    let listener = TcpListener::bind(("127.0.0.1", 8080u16))
        .await
        .expect("failed to bind");
    tcp_accept_loop(listener, handler).await;
}

async fn tcp_accept_loop(listener: TcpListener, handler: Arc<Handler>) {
    loop {
        async {
            let (tcp_stream, _remote_address) = match listener.accept().await {
                Err(_) => return,
                Ok(it) => it,
            };
            // The responses are buffered, there is no need to wait before sending small packets.
            let _ = tcp_stream.set_nodelay(true);
            let (reader, writer) = split(tcp_stream);
            let handler = handler.clone();
            tokio::spawn(async move {
                request_loop(reader, writer, handler).await;
            });
        }
        .await;
    }
}

async fn request_loop(
    mut reader: impl AsyncRead + Unpin + Sized,
    mut writer: impl AsyncWrite + Unpin + Sized,
    handler: Arc<Handler>,
) {
    let parser = Parser::default()
        .with_idle_timeout(Duration::from_secs(60))
        .with_body_read_timeout(Duration::from_millis(200))
        .with_body_max_size(64);
    let mut reader = BufReader::new(&mut reader);
    // Big enough to send the headers and the body of most responses in one write.
    let mut writer = BufWriter::with_capacity(65_536, &mut writer);
    let mut buffer1 = vec![];
    let mut buffer2 = vec![];
    let mut buffer3 = vec![];
    while let Ok((method, path)) = parser.parse_request_line(&mut reader, &mut buffer1).await {
        match path {
            b"/healthcheck" => {
                if handle_healthcheck(&method, &parser, &mut reader, &mut writer, &mut buffer2)
                    .await
                    .is_some()
                {
                    if writer.flush().await.is_err() {
                        break;
                    }
                } else {
                    let _ = writer.flush().await;
                    break;
                }
            }
            _ => {
                let path = String::from_utf8_lossy(path);
                if if let Some(entry) = handler.accept(path.as_ref()) {
                    handler
                        .handle_path(
                            &method,
                            entry,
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
                .is_some()
                {
                    if writer.flush().await.is_err() {
                        break;
                    }
                } else {
                    let _ = writer.flush().await;
                    let _ =
                        timeout(Duration::from_millis(200), copy(&mut reader, &mut sink())).await;
                    break;
                }
            }
        }
        if parser.wait_for_next_request(&mut reader).await.is_err() {
            break;
        }
    }
}

async fn handle_healthcheck<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    method: &Method,
    parser: &Parser,
    reader: &mut R,
    writer: &mut W,
    buffer: &mut Vec<u8>,
) -> Option<()> {
    if *method != Method::Head {
        Handler::write_status_line(writer, StatusCode::MethodNotAllowed).await?;
        Handler::write_headers(writer, DEFAULT_HEADERS.iter(), true).await?;
        None
    } else {
        match parser.parse_headers(reader, buffer).await {
            Err(Error::ReadTimeout | Error::UnexpectedEndOfFile) => None,
            Err(Error::RequestTooLarge) => {
                Handler::write_status_line(writer, StatusCode::RequestTooLarge).await?;
                Handler::write_headers(writer, DEFAULT_HEADERS.iter(), true).await?;
                None
            }
            Err(_) => {
                Handler::write_status_line(writer, StatusCode::BadRequest).await?;
                Handler::write_headers(writer, DEFAULT_HEADERS.iter(), true).await?;
                None
            }
            Ok(_) => {
                Handler::write_status_line(writer, StatusCode::OK).await?;
                Handler::write_headers(writer, DEFAULT_HEADERS.iter(), false).await?;
                Some(())
            }
        }
    }
}

async fn download(url: &str) -> Result<Vec<u8>, reqwest::Error> {
    let response = Client::default().get(url).send().await?;
    if !response.status().is_success() {
        panic!("failed to download {url} ({})", response.status().as_str());
    }
    Ok(response.bytes().await?.to_vec())
}
