//! Logger initialization.

use env_logger::{Builder, Env};
use std::{fmt, fmt::Write as _, io::Write};

/// Default filter of [`init_logger`], overridden by `RUST_LOG`.
const DEFAULT_FILTER: &str = "info";

/// Initialize the logger, the level is read from `RUST_LOG` (`info` by
/// default).
///
/// Messages are escaped with [`Escaped`]. With the `log-json` feature, each
/// record is a JSON object on its own line with the timestamp (RFC 3339), level,
/// target, message and session id (`transfer_id`, from `USBSAS_SESSION_ID`).
pub fn init_logger() {
    init_logger_with(DEFAULT_FILTER);
}

/// Same as [`init_logger`], with `default_filter` used when `RUST_LOG` isn't
/// set.
pub fn init_logger_with(default_filter: &str) {
    let mut builder = Builder::from_env(Env::default().filter_or("RUST_LOG", default_filter));
    set_format(&mut builder);
    builder.init();
}

#[cfg(feature = "log-json")]
fn set_format(builder: &mut Builder) {
    let session_id: String = std::env::var("USBSAS_SESSION_ID").unwrap_or_else(|_| "0".into());
    builder.format(move |buf, record| {
        write!(buf, "{{")?;
        write!(
            buf,
            "\"ts\":\"{}\",",
            time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        )?;
        write!(buf, " \"level\":\"{}\",", record.level())?;
        write!(buf, " \"target\":\"{}\",", record.target())?;
        write!(
            buf,
            " \"msg\":{},",
            serde_json::to_string(&Escaped(record.args()).to_string())?
        )?;
        write!(buf, " \"transfer_id\":\"{}\"", session_id)?;
        writeln!(buf, "}}")?;

        Ok(())
    });
}

/// Same output as env_logger's default format, with the message escaped.
#[cfg(not(feature = "log-json"))]
fn set_format(builder: &mut Builder) {
    builder.format(|buf, record| {
        let level_style = buf.default_level_style(record.level());
        writeln!(
            buf,
            "[{} {level_style}{:<5}{level_style:#} {}] {}",
            buf.timestamp(),
            record.level(),
            record.target(),
            Escaped(record.args())
        )
    });
}

/// Displays its content with the characters that could alter how a log line
/// is split or shown replaced by escape sequences:
///
/// - `\n`, `\r` and `\t` as `\n`, `\r` and `\t`,
/// - other control characters (C0, DEL, C1, including ESC) as `\u{..}`,
/// - Unicode line and paragraph separators and bidirectional text controls
///   as `\u{..}`.
///
/// Other characters, including non-ASCII letters, are kept as is.
pub struct Escaped<T>(pub T);

impl<T: fmt::Display> fmt::Display for Escaped<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(EscapeWriter(f), "{}", self.0)
    }
}

/// Writes to the inner writer with the characters listed in [`Escaped`]
/// escaped.
struct EscapeWriter<W>(W);

impl<W: fmt::Write> fmt::Write for EscapeWriter<W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut rest = s;
        while let Some((idx, c)) = rest.char_indices().find(|&(_, c)| needs_escape(c)) {
            self.0.write_str(&rest[..idx])?;
            match c {
                '\n' => self.0.write_str("\\n")?,
                '\r' => self.0.write_str("\\r")?,
                '\t' => self.0.write_str("\\t")?,
                _ => write!(self.0, "\\u{{{:x}}}", c as u32)?,
            }
            rest = &rest[idx + c.len_utf8()..];
        }
        self.0.write_str(rest)
    }
}

fn needs_escape(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            // left-to-right, right-to-left marks, Arabic letter mark, zero
            // width spaces and joiners
            '\u{061c}' | '\u{200e}'..='\u{200f}'
            // line and paragraph separators, bidi embeddings and overrides
            | '\u{2028}'..='\u{202e}'
            // word joinder, invisible operators
            | '\u{2060}'..='\u{2064}'
            // bidi isolates
            | '\u{2066}'..='\u{2069}'
            // zero width no-break space
            | '\u{feff}'
        )
}

#[cfg(test)]
mod tests {
    use super::Escaped;

    fn esc(s: &str) -> String {
        Escaped(s).to_string()
    }

    #[test]
    fn keeps_printable() {
        for s in [
            "",
            "/dir/file.txt",
            "/répertoire/fichier ①.txt",
            "a\\b \"quoted\" 'single'",
            "日本語",
        ] {
            assert_eq!(esc(s), s);
        }
    }

    #[test]
    fn escapes_line_breaks() {
        assert_eq!(
            esc("a\n[2026-11-30T10:00:00Z INFO  usbsas] forged"),
            "a\\n[2026-11-30T10:00:00Z INFO  usbsas] forged"
        );
        assert_eq!(esc("a\r\nb\tc"), "a\\r\\nb\\tc");
        assert_eq!(esc("a\u{2028}b\u{2029}c"), "a\\u{2028}b\\u{2029}c");
        assert_eq!(esc("\u{b}\u{c}\u{85}"), "\\u{b}\\u{c}\\u{85}");
    }

    #[test]
    fn escapes_controls() {
        assert_eq!(
            esc("\u{1b}[2J\u{1b}]0;x\u{7}"),
            "\\u{1b}[2J\\u{1b}]0;x\\u{7}"
        );
        assert_eq!(esc("a\0b\u{7f}c\u{9b}"), "a\\u{0}b\\u{7f}c\\u{9b}");
    }

    #[test]
    fn escapes_bidi() {
        assert_eq!(esc("evil\u{202e}txt.exe"), "evil\\u{202e}txt.exe");
        assert_eq!(
            esc("\u{061c}\u{200e}\u{200f}\u{202a}\u{2066}\u{2069}"),
            "\\u{61c}\\u{200e}\\u{200f}\\u{202a}\\u{2066}\\u{2069}"
        );
    }

    #[test]
    fn escapes_format_args() {
        let name = "x\ny";
        assert_eq!(
            Escaped(format_args!("'{name}' rejected, {}", 3)).to_string(),
            "'x\\ny' rejected, 3"
        );
    }
}
