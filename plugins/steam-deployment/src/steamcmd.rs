use std::num::NonZeroU32;
#[cfg(test)]
use std::path::Path;

use gsm_plugin_sdk::TaskProgress;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Action {
    Install,
    Update,
    Validate,
    Reinstall,
}

pub(crate) fn app_id(value: &str) -> Option<NonZeroU32> {
    let id: NonZeroU32 = value.parse().ok()?;
    (value == id.to_string()).then_some(id)
}

pub(crate) use gsm_steam_maintenance::protocol::is_login_name as login_name;

impl Action {
    pub(crate) fn downloads(self, app_id: NonZeroU32) -> gsm_steam_maintenance::protocol::Stage {
        gsm_steam_maintenance::protocol::Stage::Download {
            app_id,
            validate: self != Self::Update,
            prefetch_app_info: true,
        }
    }
}

#[cfg(test)]
fn install_args(
    app_id: NonZeroU32,
    action: Action,
    target: &Path,
    account: Option<&str>,
) -> Option<Vec<String>> {
    action.downloads(app_id).args(Some(target), account)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rejection {
    NoSubscription,
    Authentication,
    Expired,
    Unsupported,
    Connection,
    DiskFull,
    DiskWrite,
    AccessDenied,
    MissingConfiguration,
    Install,
}

fn install_rejection(line: &str, app: Option<NonZeroU32>) -> Option<Rejection> {
    let (id, reason) = line
        .strip_prefix("ERROR! Failed to install app '")?
        .split_once("' (")?;
    if app.is_none() || app_id(id) != app {
        return Some(Rejection::Install);
    }
    Some(match reason.strip_suffix(')')? {
        "Missing configuration" => Rejection::MissingConfiguration,
        "No subscription" => Rejection::NoSubscription,
        "Disk Full" => Rejection::DiskFull,
        "Disk write failure" => Rejection::DiskWrite,
        "Access Denied" => Rejection::AccessDenied,
        _ => Rejection::Install,
    })
}

pub(crate) fn rejection(line: &str) -> Option<Rejection> {
    if matches!(
        line,
        "Timed out waiting for confirmation." | "Timed out waiting for confirmation"
    ) {
        return Some(Rejection::Expired);
    }
    if line == "That Steam Guard code was invalid." {
        return Some(Rejection::Authentication);
    }
    if !line.starts_with("ERROR!") && !line.contains("FAILED (") && !line.starts_with("Fatal Error")
    {
        return None;
    }
    Some(if line == "ERROR! Failed (No subscription)" {
        Rejection::NoSubscription
    } else if [
        "Invalid Password",
        "Invalid Login Auth Code",
        "Account Logon Denied",
        "Not Logged On",
        "Steam Guard",
        "No cached credentials",
        "Two-factor code mismatch",
    ]
    .iter()
    .any(|text| line.contains(text))
    {
        Rejection::Authentication
    } else if [
        "No Connection",
        "Timeout",
        "Service Unavailable",
        "Failed to connect",
        "Steam needs to be online",
    ]
    .iter()
    .any(|text| line.contains(text))
    {
        Rejection::Connection
    } else {
        Rejection::Install
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Escape {
    Text,
    Start,
    Csi,
    Osc,
    OscEnd,
}

impl Escape {
    // ConPTY 和 Docker TTY 都可能在颜色、窗口标题序列中间分包。
    pub(crate) fn text(&mut self, byte: u8) -> bool {
        *self = match (*self, byte) {
            (Self::Text, 27) => Self::Start,
            (Self::Text, _) => return true,
            (Self::Start, b'[') => Self::Csi,
            (Self::Start, b']') => Self::Osc,
            (Self::Start, _)
            | (Self::Csi, b'@'..=b'~')
            | (Self::Osc, 7)
            | (Self::OscEnd, b'\\') => Self::Text,
            (Self::Csi, _) => Self::Csi,
            (Self::Osc, 27) => Self::OscEnd,
            (Self::Osc | Self::OscEnd, _) => Self::Osc,
        };
        false
    }
}

pub(crate) struct Output {
    app: Option<NonZeroU32>,
    pub(crate) verification_pass: bool,
    loaded: bool,
    escape: Escape,
    completed: bool,
    error: Option<Rejection>,
    partial: Vec<u8>,
    discarding: bool,
}

impl Output {
    pub(crate) fn new(app: NonZeroU32) -> Self {
        let mut output = Self::probe();
        output.app = Some(app);
        output
    }

    pub(crate) fn probe() -> Self {
        Self {
            app: None,
            verification_pass: false,
            loaded: false,
            escape: Escape::Text,
            completed: false,
            error: None,
            partial: Vec::with_capacity(4096),
            discarding: false,
        }
    }

    // SteamCMD 的进度可用 CR 覆盖，也可能分拆在几次读取中。
    pub(crate) fn read(&mut self, bytes: &[u8]) -> Option<TaskProgress> {
        let mut progress = None;
        for &byte in bytes {
            if !self.escape.text(byte) {
                continue;
            }
            if matches!(byte, b'\r' | b'\n') {
                if !self.discarding && !self.partial.is_empty() {
                    progress = self.line_end().or(progress);
                }
                self.discarding = false;
            } else if !self.discarding {
                if self.partial.len() < 4096 {
                    self.partial.push(byte);
                } else {
                    self.clear_line();
                    self.discarding = true;
                }
            }
        }
        progress.or_else(|| {
            let line = std::str::from_utf8(&self.partial).ok()?.trim();
            self.startup_progress(line)
        })
    }

    fn startup_progress(&self, line: &str) -> Option<TaskProgress> {
        // 第二段逐行忽略通用启动提示，避免覆盖同一块中更早到达的校验或修复进度。
        if self.verification_pass {
            return None;
        }
        startup_phase(line).map(sample)
    }

    fn line_end(&mut self) -> Option<TaskProgress> {
        let mut line = std::mem::take(&mut self.partial);
        let event = std::str::from_utf8(&line)
            .ok()
            .and_then(|line| self.observe(line.trim()));
        line.zeroize();
        self.partial = line;
        event
    }

    fn clear_line(&mut self) {
        self.partial.zeroize();
    }

    fn observe(&mut self, line: &str) -> Option<TaskProgress> {
        // app_info_print 的引号内可能含有 FAILED (...) 等普通文本。
        if self.app.is_some() && line.starts_with('"') && line.ends_with('"') {
            return None;
        }
        if let Some(error) = install_rejection(line, self.app).or_else(|| rejection(line)) {
            if self.error.is_none_or(|error| error == Rejection::Install) {
                self.error = Some(error);
            }
        } else if self.app.is_none() {
            match line {
                "Loading Steam API...OK" => self.loaded = true,
                "Unloading Steam API...OK" if self.loaded => self.completed = true,
                _ => (),
            }
        } else if let Some((id, result)) = line
            .strip_prefix("Success! App '")
            .and_then(|line| line.split_once("' "))
            && app_id(id) == self.app
            && matches!(result, "fully installed." | "already up to date.")
        {
            self.completed = true;
        }
        self.startup_progress(line)
            .or_else(|| self.app.and_then(|_| progress(line)))
    }

    pub(crate) fn finish(mut self, exited_successfully: bool) -> Result<bool, Rejection> {
        if !self.discarding {
            self.line_end();
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        if !exited_successfully {
            return Err(Rejection::Install);
        }
        Ok(self.completed)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.clear_line();
    }
}

pub(crate) fn sample(phase: &str) -> TaskProgress {
    TaskProgress {
        phase: phase.into(),
        bytes_transferred: 0,
        total_bytes: None,
        bytes_per_second: None,
    }
}

pub(crate) fn startup_phase(line: &str) -> Option<&'static str> {
    let line = line
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'))
        .map_or(line, |(_, rest)| rest.trim_start());
    if line.starts_with("Checking for available update")
        || line.starts_with("Verifying installation")
        || line.starts_with("Verifying update")
    {
        Some("checkingSteamCMD")
    } else if line.starts_with("Downloading update") {
        Some("downloadingSteamCMD")
    } else if line.starts_with("Installing update")
        || line.starts_with("Extracting package")
        || line.starts_with("Applying update")
    {
        Some("installingSteamCMD")
    } else if line.starts_with("Loading Steam API...") {
        Some("loadingSteamAPI")
    } else if line.starts_with("Unloading Steam API...") {
        Some("unloadingSteamAPI")
    } else if line.starts_with("Connecting anonymously to Steam")
        || line.starts_with("Logging in user")
        || line.starts_with("Waiting for client config")
        || line.starts_with("Waiting for user info")
    {
        Some("connecting")
    } else {
        None
    }
}

fn progress(line: &str) -> Option<TaskProgress> {
    let (state, suffix) = line.strip_prefix("Update state (")?.split_once(") ")?;
    let state = state.strip_prefix("0x")?;
    if state.is_empty() || !state.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (stage, counts) = suffix
        .split_once(", progress: ")
        .map_or((suffix, None), |(stage, counts)| (stage, Some(counts)));
    let phase = match stage {
        "downloading" => "downloading",
        "verifying install" | "verifying update" => "verifying",
        "preallocating" => "preallocating",
        "reconfiguring" => "preparing",
        "committing" => "committing",
        _ => return None,
    };
    let counts = counts.and_then(|counts| {
        let (_, bytes) = counts.split_once(" (")?;
        let (transferred, total) = bytes.strip_suffix(')')?.split_once(" / ")?;
        let transferred: u64 = transferred.parse().ok()?;
        let total: u64 = total.parse().ok()?;
        (total != 0 && transferred <= total).then_some((transferred, total))
    });
    Some(TaskProgress {
        phase: phase.into(),
        bytes_transferred: counts.map_or(0, |(bytes, _)| bytes),
        total_bytes: counts.map(|(_, total)| total),
        bytes_per_second: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_update_never_counts_as_game_bytes() {
        let mut output = Output::new(app_id("380870").unwrap());
        for (line, phase) in [
            (
                "[  0%] Checking for available updates...",
                "checkingSteamCMD",
            ),
            (
                "[ 25%] Downloading update (25 / 100)",
                "downloadingSteamCMD",
            ),
            ("[----] Extracting package...", "installingSteamCMD"),
            ("[----] Installing update...", "installingSteamCMD"),
            ("Loading Steam API...", "loadingSteamAPI"),
            ("Unloading Steam API...OK", "unloadingSteamAPI"),
        ] {
            assert_eq!(
                output.read(format!("{line}\r").as_bytes()),
                Some(sample(phase))
            );
        }
        assert_eq!(output.finish(true), Ok(false));
    }

    #[test]
    fn probe_requires_ordered_api_lifecycle_and_zero_exit() {
        for (body, exit, expected) in [
            ("", true, false),
            ("Loading Steam API...OK", true, false),
            (
                "Unloading Steam API...OK\nLoading Steam API...OK",
                true,
                false,
            ),
            (
                "Loading Steam API...OK\nUnloading Steam API...OK",
                false,
                false,
            ),
            (
                "Loading Steam API...OK\nERROR!\nUnloading Steam API...OK",
                true,
                false,
            ),
            (
                "\x1b[32mLoading Steam API...OK\x1b[0m\r\nUnloading Steam API...OK",
                true,
                true,
            ),
        ] {
            let mut output = Output::probe();
            for chunk in body.as_bytes().chunks(3) {
                output.read(chunk);
            }
            assert_eq!(output.finish(exit) == Ok(true), expected);
        }
    }

    #[test]
    fn command_output_handles_colour_and_inline_login_failures() {
        for (line, expected) in [
            (
                "\x1b[32mSuccess! App '380870' fully installed.\x1b[0m\r\n",
                Ok(true),
            ),
            (
                "Logging in user...FAILED (No cached credentials and @NoPromptForPassword is set)",
                Err(Rejection::Authentication),
            ),
            (
                "Connecting anonymously to Steam Public...FAILED (No Connection)",
                Err(Rejection::Connection),
            ),
            (
                "\x1b]0;Success! App '380870' fully installed.\x07",
                Ok(false),
            ),
        ] {
            let mut log = Output::new(app_id("380870").unwrap());
            for chunk in line.as_bytes().chunks(2) {
                log.read(chunk);
            }
            assert_eq!(log.finish(true), expected);
        }
    }

    #[test]
    fn app_info_values_are_not_download_signals() {
        let info = b"\"638500\"\r\n{\r\n\
            \t\"name\"\t\"FAILED (Invalid Password)\"\r\n\
            \t\"error\"\t\"ERROR! Failed to install app '638500' (Missing configuration)\"\r\n\
            \t\"progress\"\t\"Update state (0x61) downloading, progress: 20.00 (5 / 25)\"\r\n\
            \t\"description\"\t\"Success! App '638500' fully installed.\"\r\n}\r\n";
        for (next, expected) in [
            ("", Ok(false)),
            ("Success! App '638500' fully installed.", Ok(true)),
            (
                "Logging in user...FAILED (Invalid Password)",
                Err(Rejection::Authentication),
            ),
            (
                "ERROR! Failed to install app '638500' (Missing configuration)",
                Err(Rejection::MissingConfiguration),
            ),
        ] {
            let mut output = Output::new(app_id("638500").unwrap());
            for chunk in info.chunks(3) {
                assert!(output.read(chunk).is_none());
            }
            output.read(next.as_bytes());
            assert_eq!(output.finish(true), expected);
        }
    }

    #[test]
    fn installation_errors_require_the_expected_app_and_exact_fixed_reason() {
        for (line, expected) in [
            (
                "ERROR! Failed to install app '123' (No subscription)",
                Rejection::NoSubscription,
            ),
            (
                "ERROR! Failed to install app '123' (Disk Full)",
                Rejection::DiskFull,
            ),
            (
                "ERROR! Failed to install app '123' (Disk write failure)",
                Rejection::DiskWrite,
            ),
            (
                "ERROR! Failed to install app '123' (Access Denied)",
                Rejection::AccessDenied,
            ),
            (
                "ERROR! Failed to install app '123' (Missing configuration)",
                Rejection::MissingConfiguration,
            ),
            (
                "ERROR! Failed to install app '1230' (Missing configuration)",
                Rejection::Install,
            ),
            (
                "ERROR! Failed to install app '0123' (Missing configuration)",
                Rejection::Install,
            ),
            (
                "ERROR! Failed to install app '123' (Missing configuration extra)",
                Rejection::Install,
            ),
            (
                "ERROR! Failed to install app '123' (Missing configuration) https://example.invalid",
                Rejection::Install,
            ),
            (
                "ERROR! Failed to install app '124' (Disk Full)",
                Rejection::Install,
            ),
            (
                "ERROR! Failed to install app '123' (secret Disk Full)",
                Rejection::Install,
            ),
            (
                "ERROR! Failed to install app '123' (Disk Full) secret",
                Rejection::Install,
            ),
        ] {
            let mut output = Output::new(app_id("123").unwrap());
            for part in line.as_bytes().chunks(3) {
                output.read(part);
            }
            assert_eq!(output.finish(false), Err(expected));
        }
    }

    #[test]
    fn command_has_separate_arguments_and_force_directory_before_login() {
        let path = if cfg!(windows) {
            Path::new(r"C:\Game Servers\one")
        } else {
            Path::new("/data/server")
        };
        let id = app_id("232250").unwrap();
        for (action, account, validates) in [
            (Action::Install, None, true),
            (Action::Update, None, false),
            (Action::Validate, Some("Account_2"), true),
            (Action::Reinstall, Some("Account_2"), true),
        ] {
            let args = install_args(id, action, path, account).unwrap();
            let directory = args
                .iter()
                .position(|arg| arg == "+force_install_dir")
                .unwrap();
            let login = args.iter().position(|arg| arg == "+login").unwrap();
            let update = args.iter().position(|arg| arg == "+app_update").unwrap();
            assert!(directory < login && login < update);
            assert_eq!(args[directory + 1], path.to_str().unwrap());
            assert_eq!(args[login + 1], account.unwrap_or("anonymous"));
            assert_eq!(args[update + 1], "232250");
            assert_eq!(args.iter().any(|arg| arg == "validate"), validates);
        }
        assert!(install_args(id, Action::Install, path, Some("name +quit")).is_none());
        assert!(install_args(id, Action::Reinstall, Path::new("relative"), None).is_none());
        for invalid in ["0", "+1", "01", "1.0", "4294967296", "1 +quit"] {
            assert!(app_id(invalid).is_none());
        }
    }

    #[test]
    fn progress_comes_from_counts_not_percent_text() {
        let mut output = Output::new(app_id("123").unwrap());
        assert!(output.read(b"Update state (0x61) download").is_none());
        let sample = output.read(b"ing, progress: 99.9 (23 / 100)\r").unwrap();
        assert_eq!(sample.phase, "downloading");
        assert_eq!(sample.bytes_transferred, 23);
        assert_eq!(sample.total_bytes, Some(100));
        let sample = output
            .read(b"Update state (0x5) verifying install, progress: 20 (25 / 20)\n")
            .unwrap();
        assert_eq!(sample.phase, "verifying");
        assert_eq!(sample.total_bytes, None);
        assert!(output.read(b"unknown format 100%\n").is_none());
    }

    #[test]
    fn success_requires_exit_and_matching_app_without_a_terminal_error() {
        for (line, exited, expected) in [
            ("Success! App '123' fully installed.", true, Ok(true)),
            ("Success! App '123' already up to date.", true, Ok(true)),
            ("Success! App '124' fully installed.", true, Ok(false)),
            (
                "Success! App '123' fully installed.",
                false,
                Err(Rejection::Install),
            ),
            (
                "Success! App '123' fully installed.\nERROR! Failed (No subscription)",
                true,
                Err(Rejection::NoSubscription),
            ),
            (
                "FAILED (Invalid Password)",
                true,
                Err(Rejection::Authentication),
            ),
            ("OK", true, Ok(false)),
        ] {
            let mut log = Output::new(app_id("123").unwrap());
            log.read(line.as_bytes());
            assert_eq!(log.finish(exited), expected);
        }
    }

    #[test]
    fn an_oversize_line_cannot_become_a_fake_success_suffix() {
        let mut log = Output::new(app_id("123").unwrap());
        log.read(&vec![b'x'; 5000]);
        log.read(b"Success! App '123' fully installed.\r\n");
        assert_eq!(log.finish(true), Ok(false));
    }
}
