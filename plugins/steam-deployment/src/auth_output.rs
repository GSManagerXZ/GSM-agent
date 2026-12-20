use crate::{
    challenge::Kind,
    steamcmd::{Escape, Rejection, rejection, startup_phase},
};
use zeroize::Zeroize;

// 只描述最后一次固定标记的行形态；这些枚举不参与认证决策。
#[derive(Debug, Default, PartialEq)]
enum Marker {
    #[default]
    Missing,
    Alone,
    SameOk,
    NextOk,
    Interrupted,
    MixedOk,
    Mixed,
}

impl Marker {
    fn observe(&mut self, line: &str, marker: &str) {
        if line.contains(marker) {
            *self = match line.strip_prefix(marker) {
                Some("...") => Self::Alone,
                Some("...OK" | "... OK") => Self::SameOk,
                _ if line.contains("OK") => Self::MixedOk,
                _ => Self::Mixed,
            };
        } else if *self == Self::Alone {
            *self = if line == "OK" {
                Self::NextOk
            } else {
                Self::Interrupted
            };
        }
    }
}

#[derive(Debug, Default)]
enum UserShape {
    #[default]
    Missing,
    Prefixed,
    NoOk,
    ExactOk,
    AfterOk,
    BeforeOk,
}

#[derive(Default)]
struct Receipt {
    client: Marker,
    user: Marker,
    user_shape: UserShape,
    unload: Marker,
    compat: bool,
    approval: bool,
    standalone_ok: bool,
    discarded: bool,
    invalid_utf8: bool,
}

impl Receipt {
    fn observe(&mut self, line: Option<&str>, discarded: bool) {
        self.discarded |= discarded;
        self.invalid_utf8 |= line.is_none();
        // 无效行也中断相邻关系；只在换行或 EOF 观察，不以分片结尾为准。
        let line = line.unwrap_or_default();
        self.approval |= line.contains("Waiting for confirmation")
            || line.contains("Please confirm the login in your Steam Mobile app.")
            || line.contains("Please confirm the login in the Steam Mobile app on your phone.");
        self.standalone_ok |= line == "OK";
        self.compat |= line.contains("Waiting for compat in post-logon");
        self.client.observe(line, "Waiting for client config");
        const USER: &str = "Waiting for user info";
        self.user.observe(line, USER);
        if let Some((prefix, rest)) = line.split_once(USER) {
            self.user_shape = match rest {
                _ if !prefix.is_empty() => UserShape::Prefixed,
                _ if self.user == Marker::SameOk => UserShape::ExactOk,
                _ if rest.ends_with("OK") => UserShape::BeforeOk,
                _ if rest.contains("OK") => UserShape::AfterOk,
                _ => UserShape::NoOk,
            };
        }
        self.unload.observe(line, "Unloading Steam API");
    }
}

// 只记录是否可转入独立复验。混杂行本身永远不是登录成功回执。
#[derive(Debug, Default, PartialEq)]
enum MobileSequence {
    #[default]
    None,
    Approval,
    Client,
    MixedUser,
    NextOk,
    Unloaded,
    TimedOut,
    Invalid,
}

impl MobileSequence {
    fn observe(&mut self, line: &str) {
        // 旧版 SteamCMD 超时也可能在 FAILED. Timed out. 后单独打印 OK。
        if *self == Self::TimedOut || line == "Waiting for user info...FAILED. Timed out." {
            *self = Self::TimedOut;
            return;
        }
        if line.starts_with("FAILED")
            || line.starts_with("ERROR")
            || line.contains("Timed out")
            || line
                .strip_prefix("Waiting for user info")
                .is_some_and(|rest| rest.contains("FAILED") || rest.contains("ERROR"))
        {
            *self = Self::Invalid;
            return;
        }
        *self = match (&*self, line) {
            (
                Self::Approval,
                "Waiting for client config...OK" | "Waiting for client config... OK",
            ) => Self::Client,
            (Self::Client, text)
                if text
                    .strip_prefix("Waiting for user info...")
                    .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains("OK")) =>
            {
                Self::MixedUser
            }
            (Self::MixedUser, "OK") => Self::NextOk,
            (Self::NextOk, "Unloading Steam API...OK" | "Unloading Steam API... OK") => {
                Self::Unloaded
            }
            // 卸载后允许普通收尾行，但不能拼接下一次登录或挑战的回执。
            (Self::Unloaded, text)
                if !text.contains("Waiting for ")
                    && !text.contains("Unloading Steam API")
                    && !text.contains("Logging in")
                    && !text.contains("Loading Steam API")
                    && !text.contains("FAILED")
                    && !text.contains("ERROR")
                    && !text.ends_with(':')
                    && text != "OK" =>
            {
                return;
            }
            (Self::None | Self::Approval, _) => return,
            _ => Self::Invalid,
        };
    }
}

pub(crate) struct LoginOutput {
    line: Vec<u8>,
    receipt: Receipt,
    escape: Escape,
    discarded: bool,
    prompt_sent: bool,
    user_info_pending: bool,
    user_info_seen: bool,
    sequence: MobileSequence,
    login_seen: bool,
    email: bool,
    mobile: bool,
    pub(crate) failure: Option<Rejection>,
    pub(crate) phase: Option<&'static str>,
}

impl Default for LoginOutput {
    fn default() -> Self {
        Self {
            line: Vec::with_capacity(512),
            receipt: Receipt::default(),
            escape: Escape::Text,
            discarded: false,
            prompt_sent: false,
            user_info_pending: false,
            user_info_seen: false,
            sequence: MobileSequence::default(),
            login_seen: false,
            email: false,
            mobile: false,
            failure: None,
            phase: None,
        }
    }
}

impl LoginOutput {
    pub(crate) fn read(&mut self, bytes: &[u8]) -> Option<Kind> {
        self.phase = None;
        let mut requested = None;
        for &byte in bytes {
            if !self.escape.text(byte) {
                continue;
            }
            match byte {
                b'\r' | b'\n' => {
                    if let Some(kind) = self.observe_line(true) {
                        if requested.is_some_and(|previous| previous != kind) {
                            self.failure = Some(Rejection::Unsupported);
                        }
                        requested = Some(kind);
                    }
                    self.line.zeroize();
                    self.discarded = false;
                    self.prompt_sent = false;
                }
                _ if self.discarded => (),
                8 => {
                    if let Some(last) = self.line.last_mut() {
                        last.zeroize();
                        self.line.pop();
                    }
                }
                _ if byte.is_ascii_control() => (),
                _ if self.line.len() < 512 => self.line.push(byte),
                _ => {
                    self.line.zeroize();
                    self.discarded = true;
                }
            }
        }
        if self.escape == Escape::Text {
            if let Some(kind) = self.observe_line(false) {
                if requested.is_some_and(|previous| previous != kind) {
                    self.failure = Some(Rejection::Unsupported);
                }
                requested = Some(kind);
            }
        }
        requested.filter(|_| self.failure.is_none())
    }

    fn observe_line(&mut self, complete: bool) -> Option<Kind> {
        let line = std::str::from_utf8(&self.line).ok().map(str::trim);
        // CRLF 的空行不打断等待；超长或无法解码的行也要消耗此前的标记。
        if complete && (self.discarded || line != Some("")) {
            self.receipt.observe(line, self.discarded);
            self.sequence.observe(line.unwrap_or_default());
            if self.user_info_pending && line == Some("OK") {
                self.login_seen = true;
                self.user_info_seen = true;
            }
            self.user_info_pending = line == Some("Waiting for user info...");
        }
        let line = line.filter(|line| !line.is_empty())?;
        // 登录回执和 app_info_print 可能同帧，不能把尚未收齐的引号值当成登录失败。
        if line.starts_with('"') && (!complete || line.ends_with('"')) {
            return None;
        }
        self.phase = startup_phase(line).or(self.phase);
        if complete && login_success(line) {
            self.login_seen = true;
            self.user_info_seen |= line != "Logged in OK";
        } else if complete
            || line.ends_with([')', '.'])
            || line == "Timed out waiting for confirmation"
        {
            // 分片刚好停在右括号时仍可能有后缀，凭据错误须等换行或 EOF。
            self.failure = self.failure.or_else(|| {
                rejection(line)
                    .filter(|reason| complete || *reason != Rejection::InvalidCredentials)
            });
        }
        if line.starts_with(
            "Please check your email for the message from Steam, and enter the Steam Guard",
        ) {
            self.email = true;
            self.mobile = false;
        } else if line == "This account is protected by a Steam Guard mobile authenticator." {
            self.mobile = true;
            self.email = false;
        }
        if self.prompt_sent {
            return None;
        }
        let kind = match line {
            "password:" | "Password:" | "Enter password:" => Kind::Password,
            "Enter the access code from your email:" | "Enter the code from your email:" => {
                Kind::EmailCode
            }
            "Steam Guard code:" if self.email => Kind::EmailCode,
            "Steam Guard code:"
            | "Two-factor code:"
            | "Enter the current code from your Steam Guard Mobile Authenticator app:" => {
                Kind::GuardCode
            }
            "Waiting for confirmation..." | "Waiting for confirmation" if self.mobile => {
                Kind::DeviceApproval
            }
            "Please confirm the login in your Steam Mobile app."
            | "Please confirm the login in the Steam Mobile app on your phone."
            | "Waiting for confirmation in the Steam Mobile app..." => Kind::DeviceApproval,
            _ if !self.login_seen
                && (line == "Steam>"
                    || line.ends_with(':')
                        && (line.starts_with("Enter ")
                            || line.ends_with(" code:")
                            || line.ends_with(" password:"))) =>
            {
                self.failure = Some(Rejection::Unsupported);
                return None;
            }
            _ => return None,
        };
        if self.sequence == MobileSequence::Unloaded {
            self.sequence = MobileSequence::Invalid;
        } else if kind == Kind::DeviceApproval && self.sequence == MobileSequence::None {
            self.sequence = MobileSequence::Approval;
        }
        self.prompt_sent = true;
        Some(kind)
    }

    pub(crate) fn logged_in(&self) -> bool {
        self.login_seen && self.failure.is_none()
    }

    pub(crate) fn authenticated(&mut self, exit: i32) -> bool {
        self.observe_line(true);
        exit == 0 && self.logged_in()
    }

    fn intact(&self) -> bool {
        !self.receipt.discarded && !self.receipt.invalid_utf8 && self.escape == Escape::Text
    }

    pub(crate) fn mobile_candidate(&self) -> bool {
        self.sequence == MobileSequence::Unloaded && self.intact() && !self.login_seen
    }

    pub(crate) fn strict_user_info(&self) -> bool {
        self.user_info_seen && self.intact() && self.sequence == MobileSequence::None
    }

    pub(crate) fn user_timed_out(&self) -> bool {
        self.sequence == MobileSequence::TimedOut
    }

    pub(crate) fn receipt_diagnostic(&self, pending: bool, cached: bool) -> String {
        let r = &self.receipt;
        format!(
            "mode={} pending={} approval={} terminal={} client={:?} user={:?} unload={:?} standalone_ok={} discarded={} invalid_utf8={} open_escape={} user_shape={:?} compat={}",
            if cached { "cache" } else { "interactive" },
            pending,
            r.approval,
            self.login_seen,
            r.client,
            r.user,
            r.unload,
            r.standalone_ok,
            r.discarded,
            r.invalid_utf8,
            self.escape != Escape::Text,
            r.user_shape,
            r.compat,
        )
    }
}

fn login_success(line: &str) -> bool {
    matches!(line, "Waiting for user info...OK" | "Logged in OK")
        || line == "Waiting for user info... OK"
        || line
            .strip_prefix("Waiting for user info...Waiting for compat in post-logon took: ")
            .and_then(|duration| duration.strip_suffix("sOK"))
            .and_then(|duration| duration.split_once('.'))
            .is_some_and(|(seconds, fraction)| {
                !seconds.is_empty()
                    && !fraction.is_empty()
                    && seconds
                        .bytes()
                        .chain(fraction.bytes())
                        .all(|b| b.is_ascii_digit())
            })
}

impl Drop for LoginOutput {
    fn drop(&mut self) {
        self.line.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_password_prompt_and_ansi_do_not_create_duplicate_challenges() {
        let mut output = LoginOutput::default();
        assert_eq!(output.read(b"Steam Console\r\n\x1b["), None);
        assert_eq!(output.read(b"37mPass"), None);
        assert_eq!(output.read(b"word:"), Some(Kind::Password));
        assert_eq!(output.read(b"\x1b[0m "), None);
        assert_eq!(
            output.read(b"\r\nEnter the access code from your email:"),
            Some(Kind::EmailCode)
        );
        assert!(!output.authenticated(0));
        assert_eq!(output.read(b"\r\nWaiting for user info...OK\r\n"), None);
        assert!(output.authenticated(0));
        assert!(!output.authenticated(1));
    }

    #[test]
    fn ambiguous_prompts_and_earlier_auth_failure_cannot_be_misreported() {
        let mut output = LoginOutput::default();
        assert_eq!(output.read(b"Waiting for confirmation...\r\n"), None);
        assert_eq!(
            output.read(b"Please confirm the login in your Steam Mobile app.\n"),
            Some(Kind::DeviceApproval)
        );
        assert_eq!(
            output.read(b"FAILED (Invalid Login Auth Code)\nWaiting for user info...OK"),
            None
        );
        assert!(!output.authenticated(0));
    }

    #[test]
    fn current_mobile_approval_is_not_an_input_request() {
        let mut output = LoginOutput::default();
        assert_eq!(output.read(b"password: "), Some(Kind::Password));
        assert_eq!(output.read(b"\r\nThis account is protected by a Steam Guard mobile authenticator.\r\nPlease confirm the login in the Steam Mob"), None);
        assert_eq!(
            output.read(b"ile app on your phone.\r\nWaiting for confirmation..."),
            Some(Kind::DeviceApproval)
        );
        assert_eq!(
            output.read(b"\r\nTimed out waiting for confirmation."),
            None
        );
        assert_eq!(output.failure, Some(Rejection::Expired));
        assert!(!output.authenticated(0));
    }

    #[test]
    fn mobile_approval_log_fixture_requires_the_post_logon_terminal_marker() {
        let log = include_bytes!("../tests/fixtures/steam-mobile-approval.log");
        let mut output = LoginOutput::default();
        let mut approval = false;
        for chunk in log.chunks(11) {
            if output.read(chunk) == Some(Kind::DeviceApproval) {
                approval = true;
                assert!(!output.logged_in());
            }
        }
        assert!(approval);
        assert!(output.authenticated(0));

        assert!(!output.authenticated(8));
        let mut refused = LoginOutput::default();
        refused.read(b"Waiting for confirmation...FAILED (Account Logon Denied)\r\n");
        refused.read(log);
        assert_eq!(refused.failure, Some(Rejection::Authentication));
        assert!(!refused.authenticated(0));

        for invalid in ["NaNsOK", "-0.1sOK", "1.0s", "1.0sOK extra", "0.1e2sOK"] {
            let line =
                format!("Waiting for user info...Waiting for compat in post-logon took: {invalid}");
            assert!(!login_success(&line));
        }
    }

    #[test]
    fn user_info_receipt_survives_fragmentation_but_requires_a_complete_ok() {
        for separator in ["\r", "\n", "\r\n", " "] {
            let receipt = format!("Waiting for user info...{separator}\x1b[32mOK\x1b[0m");
            for end in ["", "\r\nUnloading Steam API...\r\nOK\r\n"] {
                let mut output = LoginOutput::default();
                for byte in receipt.as_bytes().chunks(1) {
                    output.read(byte);
                    assert!(!output.logged_in());
                }
                output.read(end.as_bytes());
                assert_eq!(output.logged_in(), !end.is_empty());
                assert!(output.authenticated(0));
                assert!(!output.authenticated(8));
            }
        }
    }

    #[test]
    fn only_the_next_nonempty_line_can_complete_the_user_info_receipt() {
        for text in [
            "OK",
            "Waiting for confirmation...\nOK\nWaiting for client config...\nOK\nUnloading Steam API...\nOK",
            "Waiting for user info...",
            "Waiting for user info...  OK",
            "Waiting for user info...\nOK extra\nOK",
            "Waiting for user info...\nUnloading Steam API...\nOK",
            "Waiting for user info...\n\"name\"\nOK",
            "prefix Waiting for user info...\nOK",
        ] {
            let mut output = LoginOutput::default();
            output.read(text.as_bytes());
            assert!(!output.authenticated(0));
        }
        for interrupted in [b"\xff".as_slice(), &[b'x'; 513]] {
            let mut output = LoginOutput::default();
            output.read(b"Waiting for user info...\r\n");
            output.read(interrupted);
            output.read(b"\r\nOK");
            assert!(!output.authenticated(0));
        }
    }

    #[test]
    fn mobile_context_handles_unpunctuated_fragmented_prompts_only() {
        let mut output = LoginOutput::default();
        assert_eq!(output.read(b"Waiting for confirmation"), None);
        assert_eq!(output.read(b"\r\nThis account is protected by a Steam Guard mobile authenticator.\r\nWaiting for confi"), None);
        assert_eq!(output.read(b"rmation"), Some(Kind::DeviceApproval));
        assert_eq!(output.read(b"\r\nTimed out waiting for confi"), None);
        assert_eq!(output.read(b"rmation"), None);
        assert_eq!(output.failure, Some(Rejection::Expired));
    }

    #[test]
    fn instructions_are_not_prompts_and_errors_cannot_become_login_success() {
        let mut unknown = LoginOutput::default();
        assert_eq!(unknown.read(b"Enter another code:"), None);
        assert_eq!(unknown.failure, Some(Rejection::Unsupported));
        for (description, prompt, expected) in [
            (
                "Please check your email for the message from Steam, and enter the Steam Guard\ncode from that message.\n",
                "Steam Guard code:",
                Kind::EmailCode,
            ),
            (
                "Enter the current code from your Steam Guard Mobile Authenticator app\n",
                "Two-factor code:",
                Kind::GuardCode,
            ),
            ("", "Steam Guard code:", Kind::GuardCode),
        ] {
            let mut output = LoginOutput::default();
            assert_eq!(output.read(description.as_bytes()), None);
            assert_eq!(output.read(prompt.as_bytes()), Some(expected));
            output.read(b"\nThat Steam Guard code was invalid.\nWaiting for user info...OK\n");
            assert_eq!(output.failure, Some(Rejection::Authentication));
            assert!(!output.authenticated(0));
        }
        let mut output = LoginOutput::default();
        output.read(b"Waiting for user info...OK");
        output.read(b"?\r\n");
        assert!(!output.authenticated(0));
    }
}
