//! Range-capable playback of saved recordings under the configured recordings
//! folder (`recording-audio:` protocol, SAGA-599).
//!
//! Files are opened read-only per request (no symlinks or special files) and
//! closed before returning, so playback never leaves an open handle that would
//! block moving a recording to the Recycle Bin on Windows (SAGA-600).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use sagascript_core::meeting::media::detect_audio_mime;
use sagascript_core::recording::{open_primary_track, RecordingError};
use tauri::{http, Manager};

use crate::commands::{lock_controller, SharedController};
use crate::meeting_media::empty_response;
use crate::meeting_media_range::plan_range;
use crate::trash::recording_folder;

const HEADER_PROBE_BYTES: u64 = 64;

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Strictly percent-decode one URL path segment (does not treat `+` as space,
/// rejects invalid escapes, NUL bytes, invalid UTF-8, and literal `/`).
fn percent_decode_segment(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    if out.contains(&0) || out.contains(&b'\\') {
        return None;
    }
    String::from_utf8(out).ok()
}

fn parse_folder_name(uri: &http::Uri) -> Option<String> {
    if uri.query().is_some() {
        return None;
    }
    let raw = uri.path().strip_prefix('/')?;
    percent_decode_segment(raw)
}

fn unsatisfied_range_response(total: u64) -> http::Response<Vec<u8>> {
    http::Response::builder()
        .status(416)
        .header("content-range", format!("bytes */{total}"))
        .header("accept-ranges", "bytes")
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Vec::new())
        .unwrap_or_else(|_| empty_response(500))
}

fn head_response(mime: &'static str, total: u64) -> http::Response<Vec<u8>> {
    http::Response::builder()
        .status(200)
        .header("content-type", mime)
        .header("content-length", total.to_string())
        .header("accept-ranges", "bytes")
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Vec::new())
        .unwrap_or_else(|_| empty_response(500))
}

fn open_error_status(error: &RecordingError) -> u16 {
    match error {
        RecordingError::RecoveryNeeded => 409,
        _ => 404,
    }
}

fn read_header(file: &mut File, total: u64) -> Option<Vec<u8>> {
    let mut header = vec![0u8; total.min(HEADER_PROBE_BYTES) as usize];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut header).ok()?;
    Some(header)
}

fn serve_file(mut file: File, request: &http::Request<Vec<u8>>) -> http::Response<Vec<u8>> {
    let Ok(metadata) = file.metadata() else {
        return empty_response(404);
    };
    if !metadata.is_file() {
        return empty_response(404);
    }
    let total = metadata.len();
    let modified = metadata.modified().ok();
    if total == 0 {
        return empty_response(415);
    }
    let Some(header) = read_header(&mut file, total) else {
        return empty_response(410);
    };
    let Some(mime) = detect_audio_mime(&header) else {
        return empty_response(415);
    };
    if request.method() == http::Method::HEAD {
        return head_response(mime, total);
    }
    let range = match request.headers().get("range") {
        Some(value) => match value.to_str() {
            Ok(value) => Some(value),
            Err(_) => return unsatisfied_range_response(total),
        },
        None => None,
    };
    let Ok(range) = plan_range(range, total) else {
        return unsatisfied_range_response(total);
    };
    let mut body = vec![0u8; range.length as usize];
    if file
        .seek(SeekFrom::Start(range.start))
        .and_then(|_| file.read_exact(&mut body))
        .is_err()
    {
        return empty_response(410);
    }
    let changed = file
        .metadata()
        .map(|after| {
            after.len() != total || (modified.is_some() && after.modified().ok() != modified)
        })
        .unwrap_or(true);
    if changed {
        return empty_response(410);
    }
    let mut response = http::Response::builder()
        .status(if range.partial { 206 } else { 200 })
        .header("content-type", mime)
        .header("content-length", range.length.to_string())
        .header("accept-ranges", "bytes")
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff");
    if range.partial {
        response = response.header(
            "content-range",
            format!(
                "bytes {}-{}/{total}",
                range.start,
                range.start + range.length - 1
            ),
        );
    }
    response.body(body).unwrap_or_else(|_| empty_response(500))
}

fn response_for(root: &Path, request: &http::Request<Vec<u8>>) -> http::Response<Vec<u8>> {
    if request.method() != http::Method::GET && request.method() != http::Method::HEAD {
        let mut response = empty_response(405);
        response
            .headers_mut()
            .insert("allow", http::HeaderValue::from_static("GET, HEAD"));
        return response;
    }
    let Some(folder_name) = parse_folder_name(request.uri()) else {
        return empty_response(404);
    };
    let Ok(folder) = recording_folder(root, &folder_name) else {
        return empty_response(404);
    };
    let file = match open_primary_track(&folder) {
        Ok(file) => file,
        Err(error) => return empty_response(open_error_status(&error)),
    };
    serve_file(file, request)
}

fn is_allowed_webview(label: &str) -> bool {
    label == "settings"
}

fn check_webview(label: &str) -> Option<http::Response<Vec<u8>>> {
    (!is_allowed_webview(label)).then(|| empty_response(403))
}

pub fn protocol(
    context: tauri::UriSchemeContext<'_, tauri::Wry>,
    request: http::Request<Vec<u8>>,
    responder: tauri::UriSchemeResponder,
) {
    if let Some(response) = check_webview(context.webview_label()) {
        responder.respond(response);
        return;
    }
    let Some(controller) = context.app_handle().try_state::<SharedController>() else {
        responder.respond(empty_response(500));
        return;
    };
    let root = lock_controller(&controller).settings().recordings_dir();
    tauri::async_runtime::spawn_blocking(move || {
        responder.respond(response_for(&root, &request));
    });
}

#[cfg(test)]
#[path = "recording_media_tests.rs"]
mod tests;
