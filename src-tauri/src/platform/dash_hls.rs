use crate::SoneError;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub struct HlsBridgeResult {
    pub uri: String,
    pub playlist_path: PathBuf,
    pub segment_count: usize,
    pub target_duration: u64,
}

struct HlsPlaylist {
    text: String,
    segment_count: usize,
    target_duration: u64,
}

struct Segment {
    uri: String,
    duration_secs: f64,
}

struct TemplateContext<'a> {
    base_url: Option<&'a str>,
    media: &'a str,
    timescale: u64,
    start_number: u64,
    representation_id: &'a str,
    bandwidth: u64,
}

pub fn write_hls_playlist(
    cache_dir: &Path,
    track_id: u64,
    manifest: &str,
) -> Result<HlsBridgeResult, SoneError> {
    let playlist = dash_manifest_to_hls_playlist(manifest)?;
    let dir = cache_dir.join("macos-hls");
    std::fs::create_dir_all(&dir)?;

    let hash = format!("{:x}", md5::compute(manifest.as_bytes()));
    let file_name = format!("{track_id}-{hash}.m3u8");
    let playlist_path = dir.join(&file_name);
    std::fs::write(&playlist_path, playlist.text.as_bytes())?;

    // AVFoundation refuses to treat a file:// playlist that references remote
    // segments as HLS (the AVPlayerItem never leaves the "unknown" status),
    // so the playlist has to be served over loopback HTTP.
    let server = ensure_http_server(&dir)?;
    let uri = format!(
        "http://127.0.0.1:{}/{}/{}",
        server.port, server.token, file_name
    );

    Ok(HlsBridgeResult {
        uri,
        playlist_path,
        segment_count: playlist.segment_count,
        target_duration: playlist.target_duration,
    })
}

struct HlsHttpServer {
    port: u16,
    token: String,
}

static HLS_SERVER: OnceLock<Result<HlsHttpServer, String>> = OnceLock::new();

fn ensure_http_server(serve_dir: &Path) -> Result<&'static HlsHttpServer, SoneError> {
    let result = HLS_SERVER.get_or_init(|| {
        let listener =
            TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("bind 127.0.0.1: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?
            .port();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let dir = serve_dir.to_path_buf();
        let thread_token = token.clone();
        std::thread::Builder::new()
            .name("hls-bridge-http".into())
            .spawn(move || serve_playlists(listener, dir, thread_token))
            .map_err(|e| format!("spawn server thread: {e}"))?;
        log::debug!("[dash_hls]: playlist HTTP bridge listening on 127.0.0.1:{port}");
        Ok(HlsHttpServer { port, token })
    });
    result.as_ref().map_err(|e| {
        SoneError::Audio(format!("failed to start HLS bridge HTTP server: {e}"))
    })
}

fn serve_playlists(listener: TcpListener, dir: PathBuf, token: String) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let dir = dir.clone();
        let token = token.clone();
        std::thread::spawn(move || {
            let _ = handle_playlist_request(stream, &dir, &token);
        });
    }
}

fn handle_playlist_request(
    mut stream: TcpStream,
    dir: &Path,
    token: &str,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    // Read the full request head so the client isn't cut off mid-send.
    let mut head = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return respond(&mut stream, "431 Request Header Fields Too Large", None);
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..read]);
    }

    let head_text = String::from_utf8_lossy(&head);
    let mut request_line = head_text.lines().next().unwrap_or("").split_whitespace();
    let method = request_line.next().unwrap_or("");
    let path = request_line.next().unwrap_or("");

    if method != "GET" && method != "HEAD" {
        return respond(&mut stream, "405 Method Not Allowed", None);
    }
    let Some(file_name) = playlist_file_name(path, token) else {
        return respond(&mut stream, "404 Not Found", None);
    };
    let Ok(body) = std::fs::read(dir.join(file_name)) else {
        return respond(&mut stream, "404 Not Found", None);
    };

    if method == "HEAD" {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes())?;
        return stream.flush();
    }
    respond(&mut stream, "200 OK", Some(&body))
}

/// Validates `/{token}/{name}.m3u8` and returns the playlist file name. The
/// name may only contain characters produced by `write_hls_playlist`, which
/// rules out path traversal.
fn playlist_file_name<'a>(path: &'a str, token: &str) -> Option<&'a str> {
    let rest = path.strip_prefix('/')?.strip_prefix(token)?;
    let name = rest.strip_prefix('/')?;
    let valid = name.strip_suffix(".m3u8").is_some_and(|stem| {
        !stem.is_empty()
            && stem
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    valid.then_some(name)
}

fn respond(stream: &mut TcpStream, status: &str, body: Option<&[u8]>) -> std::io::Result<()> {
    let body = body.unwrap_or(&[]);
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn dash_manifest_to_hls_playlist(manifest: &str) -> Result<HlsPlaylist, SoneError> {
    let doc = roxmltree::Document::parse(manifest)
        .map_err(|e| SoneError::Parse(format!("Invalid DASH manifest XML: {e}")))?;
    let representation = select_audio_representation(&doc)
        .ok_or_else(|| SoneError::Parse("DASH manifest has no audio representation".into()))?;

    if has_applicable_child(representation, "ContentProtection") {
        return Err(SoneError::Audio(
            "macOS AVFoundation cannot play encrypted DASH streams".into(),
        ));
    }

    let template = find_applicable_child(representation, "SegmentTemplate")
        .ok_or_else(|| SoneError::Parse("DASH manifest has no supported SegmentTemplate".into()))?;

    let initialization = template
        .attribute("initialization")
        .ok_or_else(|| SoneError::Parse("DASH SegmentTemplate has no initialization".into()))?;
    let media = template
        .attribute("media")
        .ok_or_else(|| SoneError::Parse("DASH SegmentTemplate has no media template".into()))?;
    let timescale = template
        .attribute("timescale")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1);
    let start_number = template
        .attribute("startNumber")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1);
    let representation_id = representation.attribute("id").unwrap_or("");
    let bandwidth = inherited_attribute(representation, "bandwidth")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let base_url = resolve_base_url_for_node(representation);

    let init_uri = resolve_template_url(
        base_url.as_deref(),
        initialization,
        start_number,
        Some(0),
        representation_id,
        bandwidth,
    )?;
    let template_context = TemplateContext {
        base_url: base_url.as_deref(),
        media,
        timescale,
        start_number,
        representation_id,
        bandwidth,
    };
    let segments = build_segments(template, representation, &template_context)?;

    if segments.is_empty() {
        return Err(SoneError::Parse(
            "DASH SegmentTemplate produced no media segments".into(),
        ));
    }

    let target_duration = segments
        .iter()
        .map(|segment| segment.duration_secs.ceil() as u64)
        .max()
        .unwrap_or(1)
        .max(1);

    let mut text = String::new();
    text.push_str("#EXTM3U\n");
    text.push_str("#EXT-X-VERSION:7\n");
    text.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    text.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    text.push_str(&format!("#EXT-X-TARGETDURATION:{target_duration}\n"));
    text.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{start_number}\n"));
    text.push_str(&format!(
        "#EXT-X-MAP:URI=\"{}\"\n",
        quote_hls_attr(&init_uri)
    ));
    for segment in &segments {
        text.push_str(&format!("#EXTINF:{:.6},\n", segment.duration_secs));
        text.push_str(&segment.uri);
        text.push('\n');
    }
    text.push_str("#EXT-X-ENDLIST\n");

    Ok(HlsPlaylist {
        text,
        segment_count: segments.len(),
        target_duration,
    })
}

fn select_audio_representation<'a>(
    doc: &'a roxmltree::Document<'a>,
) -> Option<roxmltree::Node<'a, 'a>> {
    let mut fallback = None;
    for representation in doc
        .descendants()
        .filter(|node| node.has_tag_name("Representation"))
    {
        fallback.get_or_insert(representation);

        let content_type = inherited_attribute(representation, "contentType").unwrap_or("");
        let mime_type = inherited_attribute(representation, "mimeType").unwrap_or("");
        if content_type.eq_ignore_ascii_case("audio")
            || mime_type.to_ascii_lowercase().starts_with("audio/")
        {
            return Some(representation);
        }
    }
    fallback
}

fn build_segments(
    template: roxmltree::Node<'_, '_>,
    representation: roxmltree::Node<'_, '_>,
    template_context: &TemplateContext<'_>,
) -> Result<Vec<Segment>, SoneError> {
    if let Some(timeline) = template
        .children()
        .find(|node| node.is_element() && node.has_tag_name("SegmentTimeline"))
    {
        return build_timeline_segments(timeline, representation, template_context);
    }

    let duration_units = template
        .attribute("duration")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            SoneError::Parse("DASH SegmentTemplate has no SegmentTimeline or duration".into())
        })?;
    let total_units = presentation_duration_secs(representation)
        .map(|duration| (duration * template_context.timescale as f64).ceil() as u64)
        .ok_or_else(|| {
            SoneError::Parse("DASH SegmentTemplate duration requires total duration".into())
        })?;
    let mut segments = Vec::new();
    let mut elapsed_units = 0_u64;
    let mut number = template_context.start_number;
    while elapsed_units < total_units {
        if segments.len() >= 20_000 {
            return Err(SoneError::Parse(
                "DASH SegmentTemplate produced too many segments".into(),
            ));
        }

        let current_duration = duration_units.min(total_units - elapsed_units);
        let uri = resolve_template_url(
            template_context.base_url,
            template_context.media,
            number,
            Some(elapsed_units),
            template_context.representation_id,
            template_context.bandwidth,
        )?;
        segments.push(Segment {
            uri,
            duration_secs: current_duration as f64 / template_context.timescale as f64,
        });
        elapsed_units = elapsed_units.saturating_add(duration_units);
        number = number.saturating_add(1);
    }
    Ok(segments)
}

fn build_timeline_segments(
    timeline: roxmltree::Node<'_, '_>,
    representation: roxmltree::Node<'_, '_>,
    template_context: &TemplateContext<'_>,
) -> Result<Vec<Segment>, SoneError> {
    let total_units = presentation_duration_secs(representation)
        .map(|duration| (duration * template_context.timescale as f64).ceil() as u64);
    let mut segments = Vec::new();
    let mut number = template_context.start_number;
    let mut current_time = 0_u64;

    for s in timeline
        .children()
        .filter(|node| node.is_element() && node.has_tag_name("S"))
    {
        let duration_units = s
            .attribute("d")
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                SoneError::Parse("DASH SegmentTimeline S entry has no duration".into())
            })?;
        if let Some(t) = s.attribute("t").and_then(|value| value.parse::<u64>().ok()) {
            current_time = t;
        }

        let repeat = s
            .attribute("r")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let count = if repeat >= 0 {
            repeat as u64 + 1
        } else {
            let total_units = total_units.ok_or_else(|| {
                SoneError::Parse(
                    "DASH SegmentTimeline negative repeat requires total duration".into(),
                )
            })?;
            if current_time >= total_units {
                0
            } else {
                (total_units - current_time).div_ceil(duration_units)
            }
        };

        for _ in 0..count {
            if segments.len() >= 20_000 {
                return Err(SoneError::Parse(
                    "DASH SegmentTimeline produced too many segments".into(),
                ));
            }
            let uri = resolve_template_url(
                template_context.base_url,
                template_context.media,
                number,
                Some(current_time),
                template_context.representation_id,
                template_context.bandwidth,
            )?;
            segments.push(Segment {
                uri,
                duration_secs: duration_units as f64 / template_context.timescale as f64,
            });
            current_time = current_time.saturating_add(duration_units);
            number = number.saturating_add(1);
        }
    }

    Ok(segments)
}

fn find_applicable_child<'a>(
    node: roxmltree::Node<'a, 'a>,
    tag_name: &str,
) -> Option<roxmltree::Node<'a, 'a>> {
    let mut chain: Vec<_> = node
        .ancestors()
        .filter(|ancestor| {
            ancestor.is_element()
                && matches!(
                    ancestor.tag_name().name(),
                    "MPD" | "Period" | "AdaptationSet"
                )
        })
        .collect();
    chain.reverse();
    chain.push(node);

    let mut found = None;
    for scope in chain {
        if let Some(child) = scope
            .children()
            .find(|child| child.is_element() && child.tag_name().name() == tag_name)
        {
            found = Some(child);
        }
    }
    found
}

fn has_applicable_child(node: roxmltree::Node<'_, '_>, tag_name: &str) -> bool {
    find_applicable_child(node, tag_name).is_some()
}

fn inherited_attribute<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    let mut chain: Vec<_> = node
        .ancestors()
        .filter(|ancestor| {
            ancestor.is_element()
                && matches!(
                    ancestor.tag_name().name(),
                    "MPD" | "Period" | "AdaptationSet"
                )
        })
        .collect();
    chain.reverse();
    chain.push(node);

    chain
        .into_iter()
        .rev()
        .find_map(|ancestor| ancestor.attribute(name))
}

fn resolve_base_url_for_node(node: roxmltree::Node<'_, '_>) -> Option<String> {
    let mut chain: Vec<_> = node
        .ancestors()
        .filter(|ancestor| {
            ancestor.is_element()
                && matches!(
                    ancestor.tag_name().name(),
                    "MPD" | "Period" | "AdaptationSet"
                )
        })
        .collect();
    chain.reverse();
    chain.push(node);

    let mut current: Option<reqwest::Url> = None;
    for scope in chain {
        let Some(base_url) = direct_child_text(scope, "BaseURL") else {
            continue;
        };
        let parsed = match current {
            Some(ref current) => current.join(&base_url).ok(),
            None => reqwest::Url::parse(&base_url).ok(),
        }?;
        current = Some(parsed);
    }

    current.map(|url| url.to_string())
}

fn direct_child_text(node: roxmltree::Node<'_, '_>, tag_name: &str) -> Option<String> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == tag_name)
        .and_then(|child| child.text())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn presentation_duration_secs(node: roxmltree::Node<'_, '_>) -> Option<f64> {
    node.ancestors()
        .chain(std::iter::once(node))
        .filter_map(|ancestor| {
            ancestor
                .attribute("mediaPresentationDuration")
                .or_else(|| ancestor.attribute("duration"))
        })
        .find_map(parse_iso8601_duration)
}

fn parse_iso8601_duration(value: &str) -> Option<f64> {
    let rest = value.strip_prefix('P')?;
    let mut in_time = false;
    let mut number = String::new();
    let mut total = 0.0;

    for ch in rest.chars() {
        if ch == 'T' {
            in_time = true;
            continue;
        }
        if ch.is_ascii_digit() || ch == '.' {
            number.push(ch);
            continue;
        }

        let parsed = number.parse::<f64>().ok()?;
        number.clear();
        match ch {
            'D' => total += parsed * 86_400.0,
            'H' if in_time => total += parsed * 3_600.0,
            'M' if in_time => total += parsed * 60.0,
            'S' if in_time => total += parsed,
            _ => return None,
        }
    }

    if number.is_empty() {
        Some(total)
    } else {
        None
    }
}

fn resolve_template_url(
    base_url: Option<&str>,
    template: &str,
    number: u64,
    time: Option<u64>,
    representation_id: &str,
    bandwidth: u64,
) -> Result<String, SoneError> {
    let expanded = expand_template(template, number, time, representation_id, bandwidth)?;
    if reqwest::Url::parse(&expanded).is_ok() {
        return Ok(expanded);
    }

    let Some(base_url) = base_url else {
        return Err(SoneError::Parse(format!(
            "DASH template URL is relative without a BaseURL: {}",
            truncate_log_field(&expanded, 80)
        )));
    };
    let base = reqwest::Url::parse(base_url)
        .map_err(|e| SoneError::Parse(format!("Invalid DASH BaseURL: {e}")))?;
    base.join(&expanded)
        .map(|url| url.to_string())
        .map_err(|e| SoneError::Parse(format!("Invalid DASH template URL: {e}")))
}

fn expand_template(
    template: &str,
    number: u64,
    time: Option<u64>,
    representation_id: &str,
    bandwidth: u64,
) -> Result<String, SoneError> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('$') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        if let Some(stripped) = after_start.strip_prefix('$') {
            out.push('$');
            rest = stripped;
            continue;
        }
        let Some(end) = after_start.find('$') else {
            return Err(SoneError::Parse("Unclosed DASH template token".into()));
        };

        let token = &after_start[..end];
        let replacement = if let Some(format_spec) = token.strip_prefix("Number") {
            format_template_value(number, format_spec)?
        } else if let Some(format_spec) = token.strip_prefix("Time") {
            format_template_value(
                time.ok_or_else(|| {
                    SoneError::Parse("DASH template uses $Time$ without timeline data".into())
                })?,
                format_spec,
            )?
        } else if let Some(format_spec) = token.strip_prefix("Bandwidth") {
            format_template_value(bandwidth, format_spec)?
        } else if token == "RepresentationID" {
            representation_id.to_string()
        } else {
            return Err(SoneError::Parse(format!(
                "Unsupported DASH template token: {}",
                truncate_log_field(token, 40)
            )));
        };
        out.push_str(&replacement);
        rest = &after_start[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn format_template_value(value: u64, format_spec: &str) -> Result<String, SoneError> {
    if format_spec.is_empty() {
        return Ok(value.to_string());
    }
    let Some(spec) = format_spec.strip_prefix('%') else {
        return Err(SoneError::Parse(format!(
            "Invalid DASH template format: {}",
            truncate_log_field(format_spec, 20)
        )));
    };
    if !(spec.ends_with('d') || spec.ends_with('u')) {
        return Err(SoneError::Parse(format!(
            "Unsupported DASH template format: {}",
            truncate_log_field(format_spec, 20)
        )));
    }

    let width_text = spec
        .trim_end_matches(['d', 'u'])
        .strip_prefix('0')
        .unwrap_or_else(|| spec.trim_end_matches(['d', 'u']));
    let width = width_text.parse::<usize>().unwrap_or(0);
    if width == 0 {
        Ok(value.to_string())
    } else {
        Ok(format!("{value:0width$}"))
    }
}

fn quote_hls_attr(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn truncate_log_field(value: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in value.chars().enumerate() {
        if idx == max_chars {
            out.push_str("...");
            return out;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_playlist_request_paths() {
        assert_eq!(
            playlist_file_name("/tok/123-abc.m3u8", "tok"),
            Some("123-abc.m3u8")
        );
        assert_eq!(playlist_file_name("/wrong/123-abc.m3u8", "tok"), None);
        assert_eq!(playlist_file_name("/tok/../evil.m3u8", "tok"), None);
        assert_eq!(playlist_file_name("/tok/a/b.m3u8", "tok"), None);
        assert_eq!(playlist_file_name("/tok/.m3u8", "tok"), None);
        assert_eq!(playlist_file_name("/tok/track.mp3", "tok"), None);
        assert_eq!(playlist_file_name("/tok", "tok"), None);
    }

    #[test]
    fn serves_playlist_over_loopback_http() {
        let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT2S">
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <Representation id="AACLC" bandwidth="96000" codecs="mp4a.40.2">
        <SegmentTemplate timescale="48000" startNumber="1" duration="96000"
          initialization="https://audio.example/init.mp4"
          media="https://audio.example/chunk-$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let cache_dir =
            std::env::temp_dir().join(format!("sone-dash-hls-test-{}", std::process::id()));
        let result = write_hls_playlist(&cache_dir, 42, manifest).unwrap();
        assert!(result.uri.starts_with("http://127.0.0.1:"));

        let url = reqwest::Url::parse(&result.uri).unwrap();
        let mut stream = TcpStream::connect((
            "127.0.0.1",
            url.port().expect("bridge URL always has a port"),
        ))
        .unwrap();
        stream
            .write_all(format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", url.path()).as_bytes())
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("#EXT-X-MAP:URI=\"https://audio.example/init.mp4\""));

        let mut stream = TcpStream::connect(("127.0.0.1", url.port().unwrap())).unwrap();
        stream
            .write_all(b"GET /bad-token/42.m3u8 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 404 Not Found\r\n"), "{response}");

        std::fs::remove_dir_all(&cache_dir).ok();
    }

    #[test]
    fn builds_hls_from_duration_segment_template() {
        let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT5S">
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <Representation id="AACLC" bandwidth="96000" codecs="mp4a.40.2">
        <SegmentTemplate timescale="48000" startNumber="1" duration="96000"
          initialization="https://audio.example/init.mp4?token=a&amp;b=1"
          media="https://audio.example/chunk-$Number%05d$.m4s?token=a&amp;b=1"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let playlist = dash_manifest_to_hls_playlist(manifest).unwrap();
        assert_eq!(playlist.segment_count, 3);
        assert_eq!(playlist.target_duration, 2);
        assert!(playlist
            .text
            .contains("#EXT-X-MAP:URI=\"https://audio.example/init.mp4?token=a&b=1\""));
        assert!(playlist
            .text
            .contains("https://audio.example/chunk-00001.m4s?token=a&b=1"));
        assert!(playlist.text.contains("#EXTINF:1.000000,"));
    }

    #[test]
    fn builds_hls_from_tidal_hires_flac_manifest() {
        // Mirrors the shape of Tidal's HI_RES_LOSSLESS DASH manifests:
        // one fMP4 FLAC representation with a $Number$ SegmentTemplate.
        let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT12.5S" minBufferTime="PT2S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011">
  <Period id="0">
    <AdaptationSet id="0" contentType="audio" mimeType="audio/mp4" segmentAlignment="true">
      <Representation id="FLAC_HIRES,48000,24" codecs="flac" bandwidth="2304000" audioSamplingRate="48000">
        <SegmentTemplate initialization="https://audio.example/hires/0.mp4?token=t" media="https://audio.example/hires/$Number$.mp4?token=t" startNumber="1" timescale="48000" duration="192000"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let playlist = dash_manifest_to_hls_playlist(manifest).unwrap();
        assert_eq!(playlist.segment_count, 4);
        assert_eq!(playlist.target_duration, 4);
        assert!(playlist
            .text
            .contains("#EXT-X-MAP:URI=\"https://audio.example/hires/0.mp4?token=t\""));
        assert!(playlist
            .text
            .contains("https://audio.example/hires/4.mp4?token=t"));
        // Final partial segment: 12.5s - 3*4s = 0.5s
        assert!(playlist.text.contains("#EXTINF:0.500000,"));
    }

    #[test]
    fn builds_hls_from_timeline_segment_template() {
        let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static">
  <BaseURL>https://audio.example/base/</BaseURL>
  <Period>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <Representation id="AACLC" bandwidth="96000" codecs="mp4a.40.2">
        <SegmentTemplate timescale="48000" initialization="init-$RepresentationID$.mp4" media="seg-$Time$.m4s">
          <SegmentTimeline>
            <S t="0" d="48000" r="1"/>
            <S d="24000"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let playlist = dash_manifest_to_hls_playlist(manifest).unwrap();
        assert_eq!(playlist.segment_count, 3);
        assert!(playlist
            .text
            .contains("#EXT-X-MAP:URI=\"https://audio.example/base/init-AACLC.mp4\""));
        assert!(playlist
            .text
            .contains("https://audio.example/base/seg-0.m4s"));
        assert!(playlist
            .text
            .contains("https://audio.example/base/seg-48000.m4s"));
        assert!(playlist
            .text
            .contains("https://audio.example/base/seg-96000.m4s"));
    }
}
