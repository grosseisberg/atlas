//! Rules every HTTP request of Atlas follows (ADR-058): only HTTPS, also
//! after a redirect, and answers of bounded size.

use crate::error::{AtlasError, Result};

/// A client builder that refuses plain HTTP, also when a server redirects
/// to it.
pub(crate) fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("atlas/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
}

/// Reads the body of `response`, failing once it exceeds `max` bytes.
pub(crate) async fn read_body(mut response: reqwest::Response, max: u64) -> Result<Vec<u8>> {
    let url = response.url().to_string();
    let too_large = || AtlasError::Network(format!("{url}: the answer is too large"));
    if response.content_length().is_some_and(|len| len > max) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| AtlasError::Network(format!("{url}: {e}")))?
    {
        if (body.len() + chunk.len()) as u64 > max {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test(flavor = "current_thread")]
    async fn plain_http_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = client_builder().no_proxy().build().unwrap();
        assert!(client.get(url).send().await.unwrap_err().is_builder());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bodies_without_a_length_are_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0u8; 1024]).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n0123456789")
                    .await;
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let get = || async { client.get(&url).send().await.unwrap() };
        assert_eq!(read_body(get().await, 10).await.unwrap(), b"0123456789");
        assert!(read_body(get().await, 9).await.is_err());
    }
}
