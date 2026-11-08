//! Show an activity's logs in a user-configured external viewer.
//!
//! The logs are written to a temporary file which is kept up to date while the
//! viewer is open, so viewers that reload changed files (e.g. Neovim 0.13+ with
//! `'autoread'`) follow new output.

use crate::model::ActivityModel;
use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tempfile::NamedTempFile;

const APPEND_INTERVAL: Duration = Duration::from_millis(50);

/// Reload the log buffer whenever the file changes, following the tail when the
/// cursor is on the last line. Neovim 0.13+ `'autoread'` watches files itself,
/// but older versions only check on focus or `CursorHold`.
const NVIM_FOLLOW_LUA: &str = r#"lua (function()
  local uv = vim.uv or vim.loop
  local buf = vim.api.nvim_get_current_buf()
  local watcher = uv.new_fs_event()
  if not watcher then return end
  local pending = false
  local function reload()
    pending = false
    if not vim.api.nvim_buf_is_valid(buf) then
      watcher:stop()
      return
    end
    local follow = {}
    local last = vim.api.nvim_buf_line_count(buf)
    for _, win in ipairs(vim.fn.win_findbuf(buf)) do
      follow[win] = vim.api.nvim_win_get_cursor(win)[1] >= last
    end
    vim.cmd('silent! checktime ' .. buf)
    last = vim.api.nvim_buf_line_count(buf)
    for win, at_end in pairs(follow) do
      if at_end and vim.api.nvim_win_is_valid(win) then
        vim.api.nvim_win_set_cursor(win, { last, 0 })
      end
    end
  end
  watcher:start(vim.api.nvim_buf_get_name(buf), {}, function()
    if not pending then
      pending = true
      vim.schedule(reload)
    end
  end)
end)()"#;

/// Turn the `log_viewer` setting into a command.
///
/// `editor` selects `$VISUAL`, then `$EDITOR`, then `vi`; anything else is
/// used as the command itself.
pub(crate) fn resolve_viewer(
    setting: &str,
    visual: Option<&str>,
    editor: Option<&str>,
) -> Vec<String> {
    let candidates = if setting.trim() == "editor" {
        [visual, editor]
    } else {
        [Some(setting), None]
    };
    candidates
        .into_iter()
        .flatten()
        .map(split_command)
        .find(|command| !command.is_empty())
        .unwrap_or_else(|| vec!["vi".to_string()])
}

pub(crate) fn resolve_viewer_from_env(setting: &str) -> Vec<String> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    resolve_viewer(setting, visual.as_deref(), editor.as_deref())
}

/// Split a command line into words, honouring quotes and backslash escapes.
pub(crate) fn split_command(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => match chars.next() {
                Some(next @ ('"' | '\\' | '$' | '`')) => current.push(next),
                Some(next) => {
                    current.push('\\');
                    current.push(next);
                }
                None => current.push('\\'),
            },
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                in_word = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            (None, c) => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

/// Build the viewer invocation for `path`.
///
/// vim-family editors open at the last line. Neovim also gets a file watcher
/// that reloads the buffer as soon as log lines are appended and keeps the
/// cursor on the last line while it is already there.
pub(crate) fn build_command(viewer: &[String], path: &Path) -> Command {
    let program = viewer.first().map(String::as_str).unwrap_or("vi");
    let mut command = Command::new(program);
    command.args(viewer.iter().skip(1));
    match Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
    {
        Some("nvim") => {
            // Ex commands end at a newline; Lua does not need them.
            let follow = NVIM_FOLLOW_LUA.replace('\n', " ");
            command.args(["+", "-c", "setlocal autoread", "-c", &follow]);
        }
        Some("vim" | "vi") => {
            command.arg("+");
        }
        _ => {}
    }
    command.arg(path);
    command
}

/// Remove terminal escape sequences (CSI, OSC and two-byte escapes) and
/// carriage returns from a log line.
pub(crate) fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Temporary log file for one activity, plus how much of the log it holds.
pub(crate) struct LogFile {
    file: NamedTempFile,
    /// Absolute number of log lines (including any discarded from the
    /// in-memory buffer) already represented in the file.
    written: usize,
}

impl LogFile {
    pub(crate) fn create(activity_name: &str) -> io::Result<Self> {
        let sanitized: String = activity_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .take(40)
            .collect();
        let file = tempfile::Builder::new()
            .prefix(&format!("devenv-{sanitized}-"))
            .suffix(".log")
            .tempfile()?;
        Ok(Self { file, written: 0 })
    }

    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Append lines not yet written. `logs` holds the newest lines and
    /// `total` is the absolute count of lines ever produced.
    pub(crate) fn sync(&mut self, logs: &VecDeque<String>, total: usize) -> io::Result<()> {
        let buffer_start = total.saturating_sub(logs.len());
        let skip = self.written.saturating_sub(buffer_start);
        let mut chunk = String::new();
        for line in logs.iter().skip(skip) {
            chunk.push_str(&strip_ansi(line));
            chunk.push('\n');
        }
        if !chunk.is_empty() {
            self.file.write_all(chunk.as_bytes())?;
            self.file.flush()?;
        }
        self.written = total;
        Ok(())
    }

    pub(crate) fn sync_from_model(
        &mut self,
        model: &Arc<RwLock<ActivityModel>>,
        activity_id: u64,
    ) -> io::Result<()> {
        let (logs, total) = {
            let Ok(model) = model.read() else {
                return Ok(());
            };
            (
                model.get_build_logs(activity_id).cloned(),
                model.get_log_line_count(activity_id),
            )
        };
        match logs {
            Some(logs) => self.sync(&logs, total),
            None => Ok(()),
        }
    }
}

/// Write the current logs to a temporary file and run the viewer on it,
/// appending new log lines until the viewer exits.
pub(crate) async fn open_in_viewer(
    model: Arc<RwLock<ActivityModel>>,
    activity_id: u64,
    viewer_setting: String,
) -> io::Result<ExitStatus> {
    let name = model
        .read()
        .ok()
        .and_then(|model| model.get_activity(activity_id).map(|a| a.name.clone()))
        .unwrap_or_else(|| format!("activity-{activity_id}"));
    let mut log_file = LogFile::create(&name)?;
    log_file.sync_from_model(&model, activity_id)?;
    let path = log_file.path().to_path_buf();
    let viewer = resolve_viewer_from_env(&viewer_setting);
    let mut command = build_command(&viewer, &path);

    let log_file = Arc::new(std::sync::Mutex::new(log_file));
    let appender = tokio::spawn({
        let log_file = log_file.clone();
        async move {
            let mut interval = tokio::time::interval(APPEND_INTERVAL);
            loop {
                interval.tick().await;
                let mut log_file = log_file.lock().unwrap_or_else(|e| e.into_inner());
                if log_file.sync_from_model(&model, activity_id).is_err() {
                    break;
                }
            }
        }
    });

    let result = tokio::task::spawn_blocking(move || command.status())
        .await
        .map_err(io::Error::other)
        .and_then(|status| status);
    appender.abort();
    drop(log_file);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(items: &[&str]) -> VecDeque<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn resolve_editor_setting_prefers_visual_then_editor() {
        assert_eq!(
            resolve_viewer("editor", Some("nvim -R"), Some("nano")),
            ["nvim", "-R"]
        );
        assert_eq!(resolve_viewer("editor", None, Some("nano")), ["nano"]);
        assert_eq!(resolve_viewer("editor", Some(" "), Some("nano")), ["nano"]);
        assert_eq!(resolve_viewer("editor", None, None), ["vi"]);
    }

    #[test]
    fn resolve_custom_command_ignores_environment() {
        assert_eq!(
            resolve_viewer("less -R +F", Some("nvim"), Some("nano")),
            ["less", "-R", "+F"]
        );
        assert_eq!(resolve_viewer("  ", Some("nvim"), None), ["vi"]);
    }

    #[test]
    fn split_command_handles_quotes_and_escapes() {
        assert_eq!(
            split_command(r#"code --wait --user-data-dir "/tmp/my dir""#),
            ["code", "--wait", "--user-data-dir", "/tmp/my dir"]
        );
        assert_eq!(split_command("a\\ b 'c d'"), ["a b", "c d"]);
        assert_eq!(split_command("x ''"), ["x", ""]);
    }

    #[test]
    fn build_command_adds_vim_family_arguments() {
        let path = Path::new("/tmp/x.log");
        let args = |viewer: &[&str]| -> Vec<String> {
            let viewer: Vec<String> = viewer.iter().map(|s| s.to_string()).collect();
            build_command(&viewer, path)
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let nvim = args(&["nvim", "-R"]);
        assert_eq!(nvim[..4], ["-R", "+", "-c", "setlocal autoread"]);
        assert_eq!(nvim[4], "-c");
        assert!(nvim[5].starts_with("lua ") && !nvim[5].contains('\n'));
        assert_eq!(nvim[6], "/tmp/x.log");
        assert_eq!(args(&["/usr/bin/vim"]), ["+", "/tmp/x.log"]);
        assert_eq!(args(&["vi"]), ["+", "/tmp/x.log"]);
        assert_eq!(args(&["nano"]), ["/tmp/x.log"]);
        assert_eq!(args(&["code", "--wait"]), ["--wait", "/tmp/x.log"]);
    }

    #[test]
    fn strip_ansi_removes_escape_sequences() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m text"), "red text");
        assert_eq!(strip_ansi("\x1b]0;title\x07after"), "after");
        assert_eq!(
            strip_ansi("\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(strip_ansi("progress\r"), "progress");
        assert_eq!(strip_ansi("plain ünïcode"), "plain ünïcode");
    }

    #[test]
    fn log_file_appends_only_new_lines() {
        let mut file = LogFile::create("my build/1").unwrap();
        assert!(file.path().to_string_lossy().contains("devenv-my-build-1-"));

        file.sync(&lines(&["a", "b"]), 2).unwrap();
        file.sync(&lines(&["a", "b", "\x1b[1mc\x1b[0m"]), 3)
            .unwrap();
        file.sync(&lines(&["a", "b", "c"]), 3).unwrap();
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), "a\nb\nc\n");
    }

    #[test]
    fn log_file_handles_discarded_buffer_lines() {
        let mut file = LogFile::create("build").unwrap();
        file.sync(&lines(&["3", "4"]), 5).unwrap();
        // The buffer rolled over: lines 5 and 6 are new, 3 and 4 were dropped.
        file.sync(&lines(&["5", "6"]), 7).unwrap();
        assert_eq!(
            std::fs::read_to_string(file.path()).unwrap(),
            "3\n4\n5\n6\n"
        );
    }
}
