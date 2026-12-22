use reqwest::Response;

pub(crate) enum Error {
    TooLarge,
    Read(reqwest::Error),
}

/// Read the complete body without buffering more than `limit` bytes.
pub(crate) async fn read(response: Response, limit: usize) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    collect(response, limit, &mut body).await?;
    Ok(body)
}

/// Keep complete chunks received before a read error or a chunk exceeds the limit.
/// Use this for best-effort inspection of provider error responses.
pub(crate) async fn prefix(response: Response, limit: usize) -> Vec<u8> {
    let mut body = Vec::new();
    let _ = collect(response, limit, &mut body).await;
    body
}

async fn collect(mut response: Response, limit: usize, body: &mut Vec<u8>) -> Result<(), Error> {
    while let Some(chunk) = response.chunk().await.map_err(Error::Read)? {
        if chunk.len() > limit - body.len() {
            return Err(Error::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(())
}
