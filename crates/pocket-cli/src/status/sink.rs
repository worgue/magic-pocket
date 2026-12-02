//! status の出力先。Python 版の `echo.*` (rich。すべて stderr) と `print` (stdout) に当たる。
//!
//! 判定の途中で出す警告も含めてすべてここを通すので、出力の順・文言・出力先を
//! 記録用の sink でテストできる。rich の折り返しと自動ハイライトは再現しない

use std::io::{IsTerminal, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Python 版の `echo` の種類 (theme の色)。`Plain` は無色 (stdout の `print` と、stderr の
/// [`Sink::note`])
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Success,
    Info,
    Warning,
    Danger,
    Log,
    Plain,
    /// Python の `print(text, end="", flush=True)` (stdout、改行しない)
    Inline,
}

impl Style {
    /// rich の theme と同じ色 (success=green / info=cyan / warning=magenta /
    /// danger=bold red / log=dim)
    fn ansi(self) -> Option<&'static str> {
        match self {
            Style::Success => Some("32"),
            Style::Info => Some("36"),
            Style::Warning => Some("35"),
            Style::Danger => Some("1;31"),
            Style::Log => Some("2"),
            Style::Plain | Style::Inline => None,
        }
    }
}

pub trait Sink {
    fn emit(&mut self, stream: Stream, style: Style, text: &str);

    fn success(&mut self, text: &str) {
        self.emit(Stream::Stderr, Style::Success, text);
    }
    fn info(&mut self, text: &str) {
        self.emit(Stream::Stderr, Style::Info, text);
    }
    fn warning(&mut self, text: &str) {
        self.emit(Stream::Stderr, Style::Warning, text);
    }
    fn danger(&mut self, text: &str) {
        self.emit(Stream::Stderr, Style::Danger, text);
    }
    fn log(&mut self, text: &str) {
        self.emit(Stream::Stderr, Style::Log, text);
    }
    /// 色を付けない stderr (static 系の進捗と結果。Python 版の `click.echo(err=True)`)
    fn note(&mut self, text: &str) {
        self.emit(Stream::Stderr, Style::Plain, text);
    }
    /// Python の `print` (stdout)
    fn print(&mut self, text: &str) {
        self.emit(Stream::Stdout, Style::Plain, text);
    }
    /// Python の `print(text, end="", flush=True)`
    fn print_inline(&mut self, text: &str) {
        self.emit(Stream::Stdout, Style::Inline, text);
    }
}

/// 端末への出力。色は stderr が端末のときだけ付ける
pub struct Terminal {
    color: bool,
}

impl Terminal {
    pub fn new() -> Self {
        Self {
            color: std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }
}

impl Sink for Terminal {
    fn emit(&mut self, stream: Stream, style: Style, text: &str) {
        match stream {
            Stream::Stdout if style == Style::Inline => {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
            Stream::Stdout => println!("{text}"),
            Stream::Stderr => {
                // stdout と行が前後しないよう、先に stdout を流す
                let _ = std::io::stdout().flush();
                match style.ansi().filter(|_| self.color) {
                    Some(code) => eprintln!("\x1b[{code}m{text}\x1b[0m"),
                    None => eprintln!("{text}"),
                }
            }
        }
    }
}

/// テスト用: 出力を記録する
#[cfg(test)]
#[derive(Default, Debug)]
pub struct Recorded(pub Vec<(Stream, Style, String)>);

#[cfg(test)]
impl Recorded {
    /// `stream` に出したもの (行は改行で終え、[`Sink::print_inline`] の分は改行を足さない)
    pub fn text(&self, stream: Stream) -> String {
        self.0
            .iter()
            .filter(|(to, _, _)| *to == stream)
            .map(|(_, style, text)| match style {
                Style::Inline => text.clone(),
                _ => format!("{text}\n"),
            })
            .collect()
    }

    pub fn stdout(&self) -> String {
        self.text(Stream::Stdout)
    }

    pub fn stderr(&self) -> String {
        self.text(Stream::Stderr)
    }
}

#[cfg(test)]
impl Sink for Recorded {
    fn emit(&mut self, stream: Stream, style: Style, text: &str) {
        self.0.push((stream, style, text.to_string()));
    }
}
