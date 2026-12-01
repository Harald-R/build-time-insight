//! Generates a standalone HTML report with the dashboard embedded.
//!
//! The dashboard is compiled into the binary so the generated file does not
//! depend on `web/report.html` being installed alongside the executable.

use std::path::Path;

use anyhow::Context;

/// The self-contained dashboard, embedded at build time.
const DASHBOARD: &str = include_str!("../web/report.html");

/// Placeholder in the dashboard that receives the encoded report.
const REPORT_MARKER: &str = "<!-- BUILD_TIME_INSIGHT_REPORT -->";

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Writes a standalone HTML report containing `report_bytes`.
///
/// `report_bytes` are the contents of a normal report file. The dashboard
/// reads them through the same path as a dragged-and-dropped report, so no
/// separate report file is needed next to the generated HTML.
pub fn write_report_html(
    report_path: &Path,
    report_bytes: &[u8],
    output: &Path,
) -> anyhow::Result<()> {
    let html = render(report_path, report_bytes);
    std::fs::write(output, html).with_context(|| format!("failed to write '{}'", output.display()))
}

/// Renders the dashboard with the report embedded as a data block.
fn render(report_path: &Path, report_bytes: &[u8]) -> String {
    let name = report_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "report.bin".into());
    let data = base64_encode(report_bytes);
    let block = format!(
        r#"<script id="embedded-report" type="text/plain" data-name="{}">{data}</script>"#,
        escape_html(&name)
    );
    DASHBOARD.replacen(REPORT_MARKER, &block, 1)
}

/// Escapes a string for use inside a double-quoted HTML attribute.
fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Encodes bytes as standard base64 without pulling in a dependency.
fn base64_encode(input: &[u8]) -> String {
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let bits = (b0 << 16) | (b1 << 8) | b2;

        output.push(BASE64_ALPHABET[((bits >> 18) & 0x3f) as usize] as char);
        output.push(BASE64_ALPHABET[((bits >> 12) & 0x3f) as usize] as char);
        output.push(if chunk.len() > 1 {
            BASE64_ALPHABET[((bits >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            BASE64_ALPHABET[(bits & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_encode() {
        for (input, expected) in [
            (&b""[..], ""),
            (&b"f"[..], "Zg=="),
            (&b"fo"[..], "Zm8="),
            (&b"foo"[..], "Zm9v"),
            (&b"foob"[..], "Zm9vYg=="),
            (&b"fooba"[..], "Zm9vYmE="),
            (&b"foobar"[..], "Zm9vYmFy"),
            (&[0x00, 0xff, 0x10][..], "AP8Q"),
        ] {
            assert_eq!(base64_encode(input), expected);
        }
    }

    #[test]
    fn test_render_embeds_report_and_name() {
        let html = render(Path::new("build/report.bin"), b"report");
        assert!(html.contains(r#"<script id="embedded-report" type="text/plain" data-name="report.bin">cmVwb3J0</script>"#));
        assert!(!html.contains(REPORT_MARKER));
    }

    #[test]
    fn test_render_escapes_report_name() {
        let html = render(Path::new(r#"a"b&c.bin"#), b"x");
        assert!(html.contains(r#"data-name="a&quot;b&amp;c.bin""#));
    }

    #[test]
    fn test_dashboard_contains_marker() {
        assert!(DASHBOARD.contains(REPORT_MARKER));
    }
}
