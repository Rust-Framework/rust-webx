//! Minimal S3 response XML parsing (quick-xml).
//!
//! Only the elements the adapter consumes are decoded; unknown tags are ignored.

use quick_xml::events::{BytesText, Event};
use quick_xml::reader::Reader;
use webx_core::storage::PartEtag;

/// Strip surrounding quotes from an S3 `ETag` header/value.
pub(crate) fn clean_etag(value: &str) -> String {
    value.trim_matches('"').trim().to_string()
}

fn text_value(text: &BytesText) -> String {
    text.xml_content(quick_xml::XmlVersion::Implicit1_0)
        .unwrap_or_default()
        .into_owned()
}

/// Read the text of the first element named `tag`.
fn text_of(body: &[u8], tag: &str) -> Option<String> {
    let mut reader = Reader::from_reader(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let tag_bytes = tag.as_bytes();
    let mut in_tag = false;
    let mut found: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(event)) if event.name().as_ref() == tag_bytes => {
                in_tag = true;
            }
            Ok(Event::Text(text)) if in_tag => {
                found = Some(text_value(&text));
            }
            Ok(Event::End(event)) if event.name().as_ref() == tag_bytes => break,
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    found
}

/// Parse `<UploadId>` from `CreateMultipartUpload` output.
pub(crate) fn parse_upload_id(body: &[u8]) -> Option<String> {
    text_of(body, "UploadId")
}

/// Parse the `<Code>` from an S3 error XML body, if present.
pub(crate) fn parse_error_code(body: &[u8]) -> Option<String> {
    text_of(body, "Code")
}

/// Parse `<Part>` entries from a `ListPartsResult` body, in S3's own order.
pub(crate) fn parse_list_parts(body: &[u8]) -> Vec<PartEtag> {
    let mut reader = Reader::from_reader(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();

    let mut parts = Vec::new();
    let mut in_part = false;
    let mut current = String::new();
    let mut number: Option<u32> = None;
    let mut etag: Option<String> = None;
    let mut size: u64 = 0;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(event)) => {
                let name = event.name();
                if name.as_ref() == b"Part" {
                    in_part = true;
                    number = None;
                    etag = None;
                    size = 0;
                } else if in_part {
                    current = String::from_utf8_lossy(name.as_ref()).into_owned();
                }
            }
            Ok(Event::Text(text)) if in_part => {
                let text = text_value(&text);
                match current.as_str() {
                    "PartNumber" => number = text.parse().ok(),
                    "ETag" => etag = Some(clean_etag(&text)),
                    "Size" => size = text.parse().unwrap_or(0),
                    _ => {}
                }
            }
            Ok(Event::End(event)) => {
                if event.name().as_ref() == b"Part" {
                    if let Some(part) = number {
                        parts.push(PartEtag {
                            part,
                            etag: etag.clone().unwrap_or_default(),
                            size,
                        });
                    }
                    in_part = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    parts
}

/// Parse `ListBucketResult` (ListObjectsV2): object keys and the optional
/// continuation token.
pub(crate) fn parse_list_objects(body: &[u8]) -> (Vec<String>, Option<String>) {
    let mut reader = Reader::from_reader(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();

    let mut keys = Vec::new();
    let mut next: Option<String> = None;
    let mut in_contents = false;
    let mut current = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(event)) => {
                let name = event.name();
                if name.as_ref() == b"Contents" {
                    in_contents = true;
                } else if in_contents || name.as_ref() == b"NextContinuationToken" {
                    current = String::from_utf8_lossy(name.as_ref()).into_owned();
                }
            }
            Ok(Event::Text(text)) => {
                let text = text_value(&text);
                match current.as_str() {
                    "Key" if in_contents => keys.push(text),
                    "NextContinuationToken" => next = Some(text),
                    _ => {}
                }
            }
            Ok(Event::End(event)) => {
                if event.name().as_ref() == b"Contents" {
                    in_contents = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (keys, next)
}
