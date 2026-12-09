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

const WRITE_ID_HEADER: &str = "x-amz-meta-nyades-write-id";
const WRITE_ID_META: &str = "nyades-write-id";

/// Clone only the request settings. Metadata belongs on PutObject/initiation;
/// If-None-Match belongs on the final object-creating operation, not the parts
/// or HEAD. rust-s3 signs the extra headers with the official request.
fn upload_bucket(bucket: &Bucket, write_id: Option<&str>, create_only: bool) -> Result<Bucket> {
    let mut request = bucket.with_extra_headers(bucket.extra_headers().clone())?;
    if let Some(id) = write_id {
        request.add_header(WRITE_ID_HEADER, id);
    }
    if create_only {
        request.add_header("if-none-match", "*");
    }
    Ok(request)
}

async fn verify_committed_write(bucket: &Bucket, key: &str, id: &str, total: u64) -> Result<()> {
    let (head, status) = retry_s3(&format!("HEAD of {key}"), || bucket.head_object(key))
        .await
        .with_context(|| format!("S3 HEAD of {key} failed"))?;
    anyhow::ensure!(status == 200, "S3 HEAD {key} returned status {status}");
    let stored = head.content_length.and_then(|n| u64::try_from(n).ok());
    anyhow::ensure!(
        stored == Some(total),
        "S3 object {key} has {stored:?} bytes, uploaded {total}"
    );
    let committed_id = head.metadata.as_ref().and_then(|m| m.get(WRITE_ID_META));
    anyhow::ensure!(
        committed_id.map(String::as_str) == Some(id),
        "S3 object {key} does not carry this invocation's write identity"
    );
    Ok(())
}

/// A lost response may be followed by 412 (the first conditional write
/// committed), 404 NoSuchUpload (multipart was already completed), or 409.
/// Never classify a foreign same-size object as our success. If readback cannot
/// prove this invocation's commit, the caller must not prune or discard its source.
async fn confirm_commit<T>(
    bucket: &Bucket,
    key: &str,
    id: &str,
    total: u64,
    result: std::result::Result<T, S3Error>,
) -> Result<()> {
    match result {
        Ok(_) => verify_committed_write(bucket, key, id, total).await,
        Err(err)
            if is_retryable(&err)
                || matches!(&err, S3Error::HttpFailWithBody(404 | 409 | 412, _)) =>
        {
            match verify_committed_write(bucket, key, id, total).await {
                Ok(()) => {
                    eprintln!("verified committed write of {key} after ambiguous S3 response");
                    Ok(())
                }
                Err(proof) => {
                    anyhow::bail!("S3 upload of {key} not verified: {err}; readback: {proof:#}")
                }
            }
        }
        Err(err) => Err(err).with_context(|| format!("S3 upload of {key} failed")),
    }
}

/// Multipart upload that holds one part in memory at a time. Every final
/// write is create-only and HEAD verifies the independent invocation identity
/// plus exact uploaded size before retention can run.
pub async fn upload_stream<R: AsyncRead + Unpin>(
    bucket: &Bucket,
    reader: &mut R,
    key: &str,
) -> Result<u64> {
    let key = s3_key(key);
    let mut buf = Vec::with_capacity(PART_SIZE);
    read_part(reader, &mut buf).await?;
    anyhow::ensure!(!buf.is_empty(), "input was empty; no object created");
    let write_id = crate::naming::unique_token()?;

    if buf.len() < PART_SIZE {
        let request = upload_bucket(bucket, Some(&write_id), true)?;
        let result = retry_s3(&format!("upload of {key}"), || {
            request.put_object_with_content_type(key, &buf, CONTENT_TYPE)
        })
        .await;
        let total = buf.len() as u64;
        confirm_commit(bucket, key, &write_id, total, result).await?;
        return Ok(total);
    }

    let initiation = upload_bucket(bucket, Some(&write_id), false)?;
    let completion = upload_bucket(bucket, None, true)?;
    let upload = retry_s3(&format!("multipart start for {key}"), || {
        initiation.initiate_multipart_upload(key, CONTENT_TYPE)
    })
    .await
    .with_context(|| format!("S3 multipart start for {key} failed"))?;

    // Errors BEFORE completion cannot have committed this upload; abort just
    // its pending multipart parts. After an uncertain completion, do not
    // blindly abort or delete: verify via HEAD and otherwise fail closed.
    let result: Result<(u64, Vec<Part>)> = async {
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
        Ok((total, parts))
    }
    .await;
    let (total, parts) = match result {
        Ok(value) => value,
        Err(err) => {
            let _ = bucket.abort_upload(key, &upload.upload_id).await;
            return Err(err);
        }
    };
    let result = retry_s3(&format!("multipart completion for {key}"), || {
        completion.complete_multipart_upload(key, &upload.upload_id, parts.clone())
    })
    .await;
    let definite_precondition = matches!(&result, Err(S3Error::HttpFailWithBody(412, _)));
    let verified = confirm_commit(bucket, key, &write_id, total, result).await;
    if verified.is_err() && definite_precondition {
        // A foreign existing key must not be deleted. This only abandons our
        // own multipart ID (R2 may already have aborted it).
        let _ = bucket.abort_upload(key, &upload.upload_id).await;
    }
    verified?;
    Ok(total)
}

pub async fn upload_file(bucket: &Bucket, local_path: &Path, key: &str) -> Result<u64> {
    let mut file = tokio::fs::File::open(local_path)
        .await
        .map_err(|e| anyhow::anyhow!("failed to open file for upload: {e}"))?;
    upload_stream(bucket, &mut file, key).await
}

// Streamed: a restore must not need the whole object in memory.
pub async fn download_to<W: AsyncWrite + Send + Unpin>(
    bucket: &Bucket,
    key: &str,
    writer: &mut W,
) -> Result<()> {
    let status = bucket.get_object_to_writer(s3_key(key), writer).await?;
    if status != 200 {
        anyhow::bail!("S3 GET {key} returned status {status}");
    }
    writer.flush().await?;
    Ok(())
}

pub async fn download_file(bucket: &Bucket, key: &str, dest: &Path) -> Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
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

#[cfg(test)]
mod conditional_write_tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;

    const ID_HEADER: &str = "x-amz-meta-nyades-write-id";

    #[derive(Clone, Copy)]
    enum Scenario {
        SmallOk,
        SmallAmbiguous,
        SmallForeign,
        WrongHead,
        MultipartOk,
        MultipartAmbiguous,
    }

    #[derive(Debug)]
    struct Seen {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        size: usize,
    }

    async fn read_request(stream: TcpStream) -> (Seen, TcpStream) {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        let mut request = line.split_whitespace();
        let method = request.next().unwrap().to_string();
        let target = request.next().unwrap().to_string();
        let mut headers = HashMap::new();
        loop {
            line.clear();
            let n = stream.read_line(&mut line).await.unwrap();
            assert!(n > 0, "incomplete synthetic request");
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
        }
        if headers
            .get("expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
        {
            stream
                .get_mut()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .unwrap();
        }
        let size = headers
            .get("content-length")
            .map(|v| v.parse::<usize>().unwrap())
            .unwrap_or(0);
        let mut remaining = size;
        let mut chunk = [0u8; 64 * 1024];
        while remaining > 0 {
            let take = remaining.min(chunk.len());
            stream.read_exact(&mut chunk[..take]).await.unwrap();
            remaining -= take;
        }
        (
            Seen {
                method,
                target,
                headers,
                size,
            },
            stream.into_inner(),
        )
    }

    async fn respond(
        mut stream: TcpStream,
        status: &str,
        headers: &[(&str, String)],
        body: &str,
        head: bool,
    ) {
        let mut response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        if !headers
            .iter()
            .any(|(h, _)| h.eq_ignore_ascii_case("content-length"))
        {
            response.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (name, val) in headers {
            response.push_str(&format!("{name}: {val}\r\n"));
        }
        response.push_str("\r\n");
        if !head {
            response.push_str(body);
        }
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    }

    // Synthetic loopback only: fake credentials, isolated ephemeral listener, no production object.
    async fn server(scenario: Scenario) -> (Box<Bucket>, JoinHandle<Vec<Seen>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let bucket = Bucket::new(
            "fixture",
            Region::Custom {
                region: "auto".into(),
                endpoint,
            },
            Credentials::new(
                Some("fixture-access"),
                Some("fixture-secret"),
                None,
                None,
                None,
            )
            .unwrap(),
        )
        .unwrap()
        .with_path_style();
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            let mut committed_id = String::new();
            let mut total = 0usize;
            let mut put_attempts = 0;
            let mut completes = 0;
            for _ in 0..9 {
                let Ok(Ok((stream, _))) =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
                else {
                    break;
                };
                let (r, stream) = read_request(stream).await;
                let mut head = false;
                let mut body = "";
                let mut headers = Vec::new();
                let status = if r.method == "HEAD" {
                    head = true;
                    headers.push(("Content-Length", total.to_string()));
                    headers.push((
                        ID_HEADER,
                        if matches!(scenario, Scenario::SmallForeign | Scenario::WrongHead) {
                            "foreign-write".into()
                        } else {
                            committed_id.clone()
                        },
                    ));
                    "200 OK"
                } else if r.method == "POST" && r.target.contains("uploads") {
                    committed_id = r.headers.get(ID_HEADER).cloned().unwrap_or_default();
                    body="<InitiateMultipartUploadResult><Bucket>fixture</Bucket><Key>fixture-key</Key><UploadId>fixture-upload</UploadId></InitiateMultipartUploadResult>";
                    "200 OK"
                } else if r.method == "PUT" && r.target.contains("partNumber") {
                    total += r.size;
                    headers.push(("ETag", "\"synthetic-part\"".into()));
                    "200 OK"
                } else if r.method == "POST" && r.target.contains("uploadId") {
                    completes += 1;
                    if matches!(scenario, Scenario::MultipartAmbiguous) {
                        if completes == 1 {
                            "503 Service Unavailable"
                        } else {
                            "404 Not Found"
                        }
                    } else {
                        "200 OK"
                    }
                } else if r.method == "DELETE" && r.target.contains("uploadId") {
                    "204 No Content"
                } else if r.method == "PUT" {
                    put_attempts += 1;
                    total = r.size;
                    if put_attempts == 1 {
                        committed_id = r.headers.get(ID_HEADER).cloned().unwrap_or_default();
                    }
                    match scenario {
                        Scenario::SmallAmbiguous => {
                            if put_attempts == 1 {
                                "503 Service Unavailable"
                            } else {
                                "412 Precondition Failed"
                            }
                        }
                        Scenario::SmallForeign => "412 Precondition Failed",
                        _ => "200 OK",
                    }
                } else {
                    panic!(
                        "unexpected synthetic fixture request {} {}",
                        r.method, r.target
                    );
                };
                seen.push(r);
                respond(stream, status, &headers, body, head).await;
                if head {
                    break;
                }
            }
            seen
        });
        (bucket, task)
    }

    fn conditional(r: &Seen) -> bool {
        r.headers.get("if-none-match").is_some_and(|v| v == "*")
    }

    #[tokio::test]
    async fn small_put_is_atomic_create_only_with_independent_write_identity() {
        let (bucket, task) = server(Scenario::SmallOk).await;
        let result = upload_stream(&bucket, &mut &b"synthetic"[..], "fixture-key").await;
        let seen = task.await.unwrap();
        assert_eq!(result.unwrap(), 9);
        assert!(
            conditional(&seen[0]),
            "actual SDK PutObject missing create-only header"
        );
        assert!(seen[0]
            .headers
            .get(ID_HEADER)
            .is_some_and(|x| x.len() == 32));
        let signed = seen[0].headers.get("authorization").unwrap();
        assert!(signed.contains("if-none-match") && signed.contains(ID_HEADER));
        assert_eq!(seen.last().unwrap().method, "HEAD");
        assert!(
            !conditional(seen.last().unwrap()),
            "do not send write precondition with readback"
        );
    }

    #[tokio::test]
    async fn ambiguous_small_write_is_reconciled_only_by_same_id_and_size() {
        let (bucket, task) = server(Scenario::SmallAmbiguous).await;
        let result = upload_stream(&bucket, &mut &b"synthetic"[..], "fixture-key").await;
        let seen = task.await.unwrap();
        assert_eq!(
            result.unwrap(),
            9,
            "same invocation committed despite ambiguous first reply"
        );
        assert!(conditional(&seen[0]) && conditional(&seen[1]));
        assert_eq!(
            seen[0].headers.get(ID_HEADER),
            seen[1].headers.get(ID_HEADER)
        );
        assert_eq!(seen.last().unwrap().method, "HEAD");
    }

    #[tokio::test]
    async fn foreign_existing_key_is_not_treated_as_success_even_with_same_length() {
        let (bucket, task) = server(Scenario::SmallForeign).await;
        let result = upload_stream(&bucket, &mut &b"synthetic"[..], "fixture-key").await;
        let seen = task.await.unwrap();
        assert!(result.is_err());
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[1].method, "HEAD",
            "412 must be reconciled before claiming outcome"
        );
        assert!(
            seen.iter().all(|r| r.method != "DELETE"),
            "must never delete existing object"
        );
    }

    #[tokio::test]
    async fn successful_status_with_wrong_write_identity_is_not_verified() {
        let (bucket, task) = server(Scenario::WrongHead).await;
        let result = upload_stream(&bucket, &mut &b"synthetic"[..], "fixture-key").await;
        let seen = task.await.unwrap();
        assert!(
            result.is_err(),
            "same size not enough to establish committed identity"
        );
        assert_eq!(seen.last().unwrap().method, "HEAD");
    }

    #[tokio::test]
    async fn multipart_has_identity_on_initiate_and_create_only_on_completion() {
        let (bucket, task) = server(Scenario::MultipartOk).await;
        let data = vec![17u8; PART_SIZE];
        let result = upload_stream(&bucket, &mut &data[..], "fixture-key").await;
        let seen = task.await.unwrap();
        assert_eq!(result.unwrap(), PART_SIZE as u64);
        assert!(seen[0]
            .headers
            .get(ID_HEADER)
            .is_some_and(|x| x.len() == 32));
        assert!(
            !conditional(&seen[1]),
            "part upload is not the final object commit"
        );
        assert!(
            conditional(&seen[2]),
            "actual SDK CompleteMultipartUpload lacks atomic guard"
        );
        assert!(
            !seen[2].headers.contains_key(ID_HEADER),
            "multipart metadata goes on initiation only"
        );
        assert_eq!(seen.last().unwrap().method, "HEAD");
    }

    #[tokio::test]
    async fn ambiguous_multipart_completion_can_be_verified_after_no_such_upload() {
        let (bucket, task) = server(Scenario::MultipartAmbiguous).await;
        let data = vec![17u8; PART_SIZE];
        let result = upload_stream(&bucket, &mut &data[..], "fixture-key").await;
        let seen = task.await.unwrap();
        assert_eq!(result.unwrap(), PART_SIZE as u64);
        let final_requests: Vec<_> = seen
            .iter()
            .filter(|r| r.method == "POST" && r.target.contains("uploadId"))
            .collect();
        assert_eq!(final_requests.len(), 2);
        assert!(final_requests.iter().all(|r| conditional(r)));
        assert_eq!(seen.last().unwrap().method, "HEAD");
        assert!(
            seen.iter().all(|r| r.method != "DELETE"),
            "verified completion must not abort or delete"
        );
    }

    #[tokio::test]
    async fn empty_input_does_not_create_an_object_that_needs_deletion() {
        let (bucket, task) = server(Scenario::SmallOk).await;
        let result = upload_stream(&bucket, &mut &b""[..], "fixture-key").await;
        let seen = task.await.unwrap();
        assert!(result.is_err());
        assert!(seen.is_empty(), "empty input must not touch storage");
    }
}
