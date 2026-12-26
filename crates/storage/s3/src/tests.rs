//! Adapter tests: mock transport replay, known-answer SigV4 vectors,
//! multipart flow, listing pagination, 404/error semantics, pre-signed URLs.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use http::{Request, Response};
use webx_core::error::Error;
use webx_core::storage::IObjectStore;

use crate::options::S3Options;
use crate::signing::{S3Clock, Signer};
use crate::store::S3ObjectStore;
use crate::transport::S3Transport;

/// Fixture timestamp from the aws-sigv4 test-suite vector: 2015-08-30T12:36:00Z.
const FIXED_EPOCH: u64 = 1_440_938_160;

fn fixed_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(FIXED_EPOCH)
}

fn options() -> S3Options {
    S3Options::new(
        "http://localhost:9000",
        "us-east-1",
        "examplebucket",
        "AKIDEXAMPLE",
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
    )
}

fn response(status: u16, body: &str, headers: &[(&str, &str)]) -> Response<Vec<u8>> {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(body.as_bytes().to_vec()).unwrap()
}

struct MockTransport {
    requests: Arc<Mutex<Vec<Request<Vec<u8>>>>>,
    responses: Mutex<VecDeque<Response<Vec<u8>>>>,
}

impl MockTransport {
    fn new(responses: Vec<Response<Vec<u8>>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            responses: Mutex::new(VecDeque::from(responses)),
        })
    }

    fn requests(&self) -> Vec<Request<Vec<u8>>> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl S3Transport for MockTransport {
    async fn send(&self, request: Request<Vec<u8>>) -> Result<Response<Vec<u8>>, Error> {
        self.requests.lock().unwrap().push(request);
        let response = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Response::builder().status(200).body(Vec::new()).unwrap());
        Ok(response)
    }
}

struct FixedClock(SystemTime);

impl S3Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

fn build(transport: Arc<MockTransport>, options: S3Options) -> S3ObjectStore {
    let clock = Arc::new(FixedClock(fixed_time()));
    S3ObjectStore::with_transport_and_clock(options, transport, clock).unwrap()
}

#[test]
fn signs_known_vector_header_authorization() {
    use aws_sigv4::http_request::{SignableBody, SigningSettings};

    let signer = Signer::for_test("service", &options());
    let settings = SigningSettings::default();

    // Reuse the internal wiring path with fixture-matching settings.
    let request = signer
        .sign_with(
            "GET",
            "https://example.amazonaws.com/",
            &[],
            SignableBody::Bytes(&[]),
            settings,
            fixed_time(),
        )
        .unwrap();
    let authorization = request
        .headers()
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap();

    assert_eq!(
        authorization,
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
         SignedHeaders=host;x-amz-date, \
         Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
    );
}

#[test]
fn presigns_known_vector_query() {
    let signer = Signer::for_test("service", &options());
    let url = signer
        .presign(
            "GET",
            "https://example.amazonaws.com/",
            Duration::from_secs(3600),
            fixed_time(),
            false,
        )
        .unwrap();

    assert!(url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    assert!(url
        .contains("X-Amz-Credential=AKIDEXAMPLE%2F20150830%2Fus-east-1%2Fservice%2Faws4_request"));
    assert!(url.contains("X-Amz-Date=20150830T123600Z"));
    assert!(url.contains("X-Amz-Expires=3600"));
    assert!(url.contains("X-Amz-SignedHeaders=host"));
    assert!(url.contains(
        "X-Amz-Signature=e93c787ed7f371d5c6b165c1b38ede9550f4dce4144713e844b25b7192d3865d"
    ));
}

#[tokio::test]
async fn put_sends_signed_put_request() {
    let transport = MockTransport::new(vec![response(200, "", &[("etag", "\"etag123\"")])]);
    let store = build(transport.clone(), options());

    let meta = store
        .put("cover.json", b"hello".to_vec(), "application/json")
        .await
        .unwrap();

    assert_eq!(meta.etag, "etag123");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method().as_str(), "PUT");
    assert!(request.uri().path().ends_with("/examplebucket/cover.json"));
    assert_eq!(
        request.headers().get("content-type").unwrap(),
        "application/json"
    );
    let authorization = request
        .headers()
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(authorization.starts_with("AWS4-HMAC-SHA256 "));
    assert!(request.headers().contains_key("x-amz-content-sha256"));
    assert!(request.headers().contains_key("x-amz-date"));
    assert_eq!(request.body().as_slice(), b"hello");
}

#[tokio::test]
async fn get_head_delete_treat_404_as_absent() {
    let transport = MockTransport::new(vec![
        response(404, "", &[]),
        response(404, "", &[]),
        response(404, "", &[]),
    ]);
    let store = build(transport.clone(), options());

    assert!(store.get("missing").await.unwrap().is_none());
    assert!(store.head("missing").await.unwrap().is_none());
    assert!(store.delete("missing").await.is_ok());
}

#[tokio::test]
async fn multipart_upload_full_flow() {
    let initiate =
        "<InitiateMultipartUploadResult><UploadId>u123</UploadId></InitiateMultipartUploadResult>";
    let list_parts = "<ListPartsResult><Part><PartNumber>1</PartNumber><ETag>\"etag1\"</ETag><Size>5</Size></Part><Part><PartNumber>2</PartNumber><ETag>\"etag2\"</ETag><Size>5</Size></Part></ListPartsResult>";
    let complete =
        "<CompleteMultipartUploadResult><ETag>\"final\"</ETag></CompleteMultipartUploadResult>";

    let transport = MockTransport::new(vec![
        response(200, initiate, &[]),
        response(200, "", &[("etag", "\"etag1\"")]),
        response(200, "", &[("etag", "\"etag2\"")]),
        response(200, list_parts, &[]),
        // `complete_upload` re-fetches the part list to build the complete XML.
        response(200, list_parts, &[]),
        response(200, complete, &[("etag", "\"final\"")]),
    ]);
    let store = build(transport.clone(), options());

    let upload = store.begin_upload("clip.mp4", "video/mp4").await.unwrap();
    assert!(upload.as_str().starts_with("u123\n"));

    let part1 = store.put_part(&upload, 1, b"hello".to_vec()).await.unwrap();
    let part2 = store.put_part(&upload, 2, b"world".to_vec()).await.unwrap();
    assert_eq!(part1.etag, "etag1");
    assert_eq!(part2.etag, "etag2");

    let listed = store.list_parts(&upload).await.unwrap();
    assert_eq!(listed.len(), 2);

    let meta = store.complete_upload(upload).await.unwrap();
    assert_eq!(meta.etag, "final");
    assert_eq!(meta.size, 10);

    let requests = transport.requests();
    let complete_request = requests.last().unwrap();
    assert_eq!(complete_request.method().as_str(), "POST");
    assert!(complete_request
        .uri()
        .query()
        .unwrap()
        .contains("uploadId=u123"));
    let body = String::from_utf8(complete_request.body().clone()).unwrap();
    assert!(body.contains("<PartNumber>1</PartNumber>"));
    assert!(body.contains("<PartNumber>2</PartNumber>"));
    assert!(body.contains("<ETag>\"etag1\"</ETag>"));
    assert!(body.contains("<ETag>\"etag2\"</ETag>"));
}

#[tokio::test]
async fn list_prefix_paginates_via_list_objects_v2() {
    let first = "<ListBucketResult><Contents><Key>prefix/a</Key></Contents><Contents><Key>prefix/b</Key></Contents><IsTruncated>true</IsTruncated><NextContinuationToken>tok2</NextContinuationToken></ListBucketResult>";
    let second = "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";

    let opts = options().with_key_prefix("prefix");
    let transport = MockTransport::new(vec![response(200, first, &[]), response(200, second, &[])]);
    let store = build(transport.clone(), opts);

    let page = store.list_prefix("", None, None).await.unwrap();
    assert_eq!(page.keys, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(page.next_continuation, Some("tok2".to_string()));

    let next = store
        .list_prefix("", None, page.next_continuation.as_deref())
        .await
        .unwrap();
    assert!(next.keys.is_empty());
    assert!(next.next_continuation.is_none());

    let requests = transport.requests();
    assert!(requests[0].uri().query().unwrap().contains("list-type=2"));
    assert!(requests[0].uri().query().unwrap().contains("prefix=prefix"));
}

#[tokio::test]
async fn non_2xx_maps_to_core_error_with_s3_code() {
    let denied = "<Error><Code>AccessDenied</Code></Error>";
    let transport = MockTransport::new(vec![
        response(403, denied, &[]),
        response(500, "<Error><Code>InternalError</Code></Error>", &[]),
    ]);
    let store = build(transport.clone(), options());

    let forbidden = store
        .put("k", b"x".to_vec(), "text/plain")
        .await
        .unwrap_err();
    assert_eq!(forbidden.status_code(), 403);
    assert!(forbidden.detail().unwrap().contains("AccessDenied"));

    let bad_gateway = store
        .put("k", b"x".to_vec(), "text/plain")
        .await
        .unwrap_err();
    assert_eq!(bad_gateway.status_code(), 502);
}

#[tokio::test]
async fn presign_url_carries_signing_query_parameters() {
    let transport = MockTransport::new(vec![]);
    let store = build(transport.clone(), options());

    let put_url = store.presign_put("a/b", Duration::from_secs(300)).unwrap();
    assert!(put_url.contains("X-Amz-Expires=300"));
    assert!(put_url.contains("X-Amz-Signature="));
    assert!(put_url.contains("/examplebucket/a/b"));

    let get_url = store.presign_get("a/b", Duration::from_secs(300)).unwrap();
    assert!(get_url.contains("X-Amz-Expires=300"));
    assert!(get_url.contains("X-Amz-Signature="));
}

#[tokio::test]
async fn key_prefix_is_applied_to_request_path() {
    let opts = options().with_key_prefix("recordings");
    let transport = MockTransport::new(vec![response(200, "", &[("etag", "\"e\"")])]);
    let store = build(transport.clone(), opts);

    store
        .put("clip.mp4", b"1234".to_vec(), "video/mp4")
        .await
        .unwrap();
    let request = transport.requests().into_iter().next().unwrap();
    assert!(request
        .uri()
        .path()
        .ends_with("/examplebucket/recordings/clip.mp4"));
}

#[tokio::test]
async fn virtual_hosted_style_addresses_bucket_in_host() {
    let opts = options().with_path_style(false);
    let transport = MockTransport::new(vec![response(200, "", &[("etag", "\"e\"")])]);
    let store = build(transport.clone(), opts);

    store.put("k", b"x".to_vec(), "text/plain").await.unwrap();
    let request = transport.requests().into_iter().next().unwrap();
    assert_eq!(
        request
            .uri()
            .authority()
            .map(|authority| authority.as_str()),
        Some("examplebucket.localhost:9000")
    );
    assert_eq!(request.uri().path(), "/k");
}

/// Live S3/MinIO roundtrip. Skipped unless the environment provides
/// `S3_ENDPOINT`, `S3_REGION`, `S3_BUCKET`, `S3_ACCESS_KEY_ID`,
/// `S3_SECRET_ACCESS_KEY`.
#[tokio::test]
#[ignore = "env-driven live S3/MinIO integration; skipped by default"]
async fn live_s3_roundtrip() {
    let Ok(endpoint) = std::env::var("S3_ENDPOINT") else {
        return;
    };
    let region = std::env::var("S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    let bucket = std::env::var("S3_BUCKET").expect("S3_BUCKET");
    let access_key_id = std::env::var("S3_ACCESS_KEY_ID").expect("S3_ACCESS_KEY_ID");
    let secret_access_key = std::env::var("S3_SECRET_ACCESS_KEY").expect("S3_SECRET_ACCESS_KEY");

    let options = S3Options::new(endpoint, region, bucket, access_key_id, secret_access_key);
    let store = S3ObjectStore::new(options).unwrap();

    let key = format!("s3-adapter-test/{}.bin", std::process::id());
    let body = b"live roundtrip payload".to_vec();
    let meta = store
        .put(&key, body.clone(), "application/octet-stream")
        .await
        .unwrap();
    let fetched = store.get(&key).await.unwrap().expect("object must exist");
    assert_eq!(fetched.bytes, body);
    assert_eq!(fetched.meta.etag, meta.etag);
    store.delete(&key).await.unwrap();
    assert!(store.get(&key).await.unwrap().is_none());
}
