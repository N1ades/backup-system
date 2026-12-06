use crate::config::Config;
use anyhow::{Context, Result};
use s3::bucket::Bucket;
use s3::command::{Command, Multipart};
use s3::creds::Credentials;
use s3::error::S3Error;
use s3::region::Region;
use s3::request::tokio_backend::HyperRequest;
use s3::request::Request;
use s3::serde_types::Part;
use std::future::Future;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub struct RemoteObject {
    pub key: String,
    pub size: u64,
}

pub fn bucket(cfg: &Config) -> Result<Box<Bucket>> {
    let region = Region::Custom {
        region: cfg.s3_region.clone(),
        endpoint: cfg.s3_endpoint.clone(),
    };
    let credentials = Credentials::new(
        Some(&cfg.s3_access_key),
        Some(&cfg.s3_secret_key),
        None,
        None,
        None,
    )?;
    let mut b = Bucket::new(&cfg.s3_bucket, region, credentials)?;
    if cfg.s3_path_style {
        b = b.with_path_style();
    }
    Ok(b)
}

fn s3_key(key: &str) -> &str {
    key.strip_prefix('/').unwrap_or(key)
}

const PART_SIZE: usize = s3::bucket::CHUNK_SIZE;
const CONTENT_TYPE: &str = "application/octet-stream";
const MAX_ATTEMPTS: usize = 5;
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);

fn is_retryable(err: &S3Error) -> bool {
    match err {
        S3Error::HttpFailWithBody(status, _) => matches!(*status, 408 | 429 | 500..=599),
        S3Error::Hyper(_) | S3Error::Io(_) => true,
        _ => false,
    }
}

async fn retry_s3_with_delay<T, F, Fut>(
    op: &str,
    base_delay: Duration,
    mut f: F,
) -> std::result::Result<T, S3Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, S3Error>>,
{
    let mut attempt = 1;
    loop {
        match f().await {
            Ok(v) => return Ok(v),
            Err(err) if attempt < MAX_ATTEMPTS && is_retryable(&err) => {
                let delay = base_delay * (1u32 << (attempt - 1));
                eprintln!(
                    "S3 transient error during {op} (attempt {attempt}/{MAX_ATTEMPTS}), retrying in {:.1}s: {err}",
                    delay.as_secs_f32()
                );
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn retry_s3<T, F, Fut>(op: &str, f: F) -> std::result::Result<T, S3Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, S3Error>>,
{
    retry_s3_with_delay(op, INITIAL_RETRY_DELAY, f).await
}

/// Upload one multipart chunk without aborting the upload on failure.
/// `Bucket::put_multipart_chunk` aborts the multipart upload on any non-2xx
/// status, which prevents retrying a transient 503/429 on the same `upload_id`
/// and also takes `Vec<u8>` by value.
async fn put_part(
    bucket: &Bucket,
    key: &str,
    part_number: u32,
    upload_id: &str,
    chunk: &[u8],
) -> std::result::Result<Part, S3Error> {
    let command = Command::PutObject {
        content: chunk,
        multipart: Some(Multipart::new(part_number, upload_id)),
        content_type: CONTENT_TYPE,
    };
    let request = HyperRequest::new(bucket, key, command).await?;
    let response_data = request.response_data(true).await?;
    if !(200..300).contains(&response_data.status_code()) {
        return Err(S3Error::HttpFailWithBody(
            response_data.status_code(),
            response_data.as_str().unwrap_or_default().to_string(),
        ));
    }
    let etag = response_data.as_str()?;
    Ok(Part {
        etag: etag.to_string(),
        part_number,
    })
}

async fn read_part<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut Vec<u8>) -> Result<()> {
    buf.clear();
    while buf.len() < PART_SIZE {
        let n = (&mut *reader)
            .take((PART_SIZE - buf.len()) as u64)
            .read_to_end(buf)
            .await?;
        if n == 0 {
            break;
        }
    }
    Ok(())
}

/// Multipart upload that holds one part in memory at a time.
/// `Bucket::put_object_stream` queues every part before sending any, so its
/// memory grows with the object; this does not. Returns the uploaded size,
/// after checking it against what the bucket reports.
pub async fn upload_stream<R: AsyncRead + Unpin>(bucket: &Bucket, reader: &mut R, key: &str) -> Result<u64> {
    let key = s3_key(key);
    let mut buf = Vec::with_capacity(PART_SIZE);
    read_part(reader, &mut buf).await?;
    let total = if buf.len() < PART_SIZE {
        retry_s3(&format!("upload of {key}"), || {
            bucket.put_object_with_content_type(key, &buf, CONTENT_TYPE)
        })
        .await
        .with_context(|| format!("S3 upload of {key} failed"))?;
        buf.len() as u64
    } else {
        let upload = retry_s3(&format!("multipart start for {key}"), || {
            bucket.initiate_multipart_upload(key, CONTENT_TYPE)
        })
        .await
        .with_context(|| format!("S3 multipart start for {key} failed"))?;
        let result: Result<u64> = async {
            let mut parts = Vec::new();
            let mut total = 0u64;
            while !buf.is_empty() {
                total += buf.len() as u64;
                let number = parts.len() as u32 + 1;
                let part = retry_s3(&format!("upload of part {number} of {key}"), || {
                    put_part(bucket, key, number, &upload.upload_id, &buf)
                })
                .await
                .with_context(|| format!("S3 upload of part {number} of {key} failed"))?;
                parts.push(part);
                read_part(reader, &mut buf).await?;
            }
            retry_s3(&format!("multipart completion for {key}"), || {
                bucket.complete_multipart_upload(key, &upload.upload_id, parts.clone())
            })
            .await
            .with_context(|| format!("S3 multipart completion for {key} failed"))?;
            Ok(total)
        }
        .await;
        if result.is_err() {
            let _ = bucket.abort_upload(key, &upload.upload_id).await;
        }
        result?
    };
    let (head, _) = retry_s3(&format!("HEAD of {key}"), || bucket.head_object(key))
        .await
        .with_context(|| format!("S3 HEAD of {key} failed"))?;
    let stored = head.content_length.unwrap_or(-1);
    if stored != total as i64 {
        anyhow::bail!("S3 object {key} has {stored} bytes, uploaded {total}");
    }
    Ok(total)
}

pub async fn upload_file(bucket: &Bucket, local_path: &Path, key: &str) -> Result<u64> {
    let mut file = tokio::fs::File::open(local_path)
        .await
        .map_err(|e| anyhow::anyhow!("failed to open file for upload: {e}"))?;
    upload_stream(bucket, &mut file, key).await
}

// Streamed: a restore must not need the whole object in memory.
pub async fn download_to<W: AsyncWrite + Send + Unpin>(bucket: &Bucket, key: &str, writer: &mut W) -> Result<()> {
    let status = bucket.get_object_to_writer(s3_key(key), writer).await?;
    if status != 200 {
        anyhow::bail!("S3 GET {key} returned status {status}");
    }
    writer.flush().await?;
    Ok(())
}

pub async fn download_file(bucket: &Bucket, key: &str, dest: &Path) -> Result<()> {
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| anyhow::anyhow!("failed to create download file: {e}"))?;
    download_to(bucket, key, &mut file).await
}

pub async fn delete_object(bucket: &Bucket, key: &str) -> Result<()> {
    let key = s3_key(key);
    retry_s3(&format!("delete of {key}"), || bucket.delete_object(key))
        .await
        .with_context(|| format!("S3 delete of {key} failed"))?;
    Ok(())
}

pub async fn list_all(bucket: &Bucket) -> Result<Vec<RemoteObject>> {
    let pages = retry_s3("bucket listing", || bucket.list("".to_string(), None))
        .await
        .context("S3 bucket listing failed")?;
    let mut out = Vec::new();
    for page in pages {
        for obj in page.contents {
            out.push(RemoteObject {
                key: obj.key,
                size: obj.size,
            });
        }
    }
    Ok(out)
}

pub async fn used_bytes(bucket: &Bucket) -> Result<u64> {
    let objects = list_all(bucket).await?;
    Ok(objects.iter().map(|o| o.size).sum())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn retryable_status_classification() {
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(
                is_retryable(&S3Error::HttpFailWithBody(status, String::new())),
                "HTTP {status} should be retryable"
            );
        }
        for status in [400, 401, 403, 404, 409] {
            assert!(
                !is_retryable(&S3Error::HttpFailWithBody(status, String::new())),
                "HTTP {status} should not be retryable"
            );
        }
        assert!(is_retryable(&S3Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset"
        ))));
    }

    #[tokio::test]
    async fn retries_transient_errors_until_success() {
        let attempts = AtomicUsize::new(0);
        let value = retry_s3_with_delay("test", Duration::ZERO, || {
            let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if n < 3 {
                    Err(S3Error::HttpFailWithBody(503, "ServiceUnavailable".into()))
                } else {
                    Ok("ok")
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(value, "ok");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        let attempts = AtomicUsize::new(0);
        let err = retry_s3_with_delay("test", Duration::ZERO, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>(S3Error::HttpFailWithBody(403, "AccessDenied".into())) }
        })
        .await
        .unwrap_err();
        assert!(matches!(err, S3Error::HttpFailWithBody(403, _)));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stops_after_max_attempts() {
        let attempts = AtomicUsize::new(0);
        let err = retry_s3_with_delay("test", Duration::ZERO, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>(S3Error::HttpFailWithBody(503, "ServiceUnavailable".into())) }
        })
        .await
        .unwrap_err();
        assert!(matches!(err, S3Error::HttpFailWithBody(503, _)));
        assert_eq!(attempts.load(Ordering::SeqCst), MAX_ATTEMPTS);
    }
}
