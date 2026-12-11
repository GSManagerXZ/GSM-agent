use crate::model::Run;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CrashCondition {
    #[default]
    OnFailure,
    Always,
}

fn default_crash_delay() -> u32 {
    3
}
fn default_max_retries() -> u32 {
    3
}
fn default_stable_window() -> u32 {
    60
}

fn deserialize_u32<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let value = f64::deserialize(deserializer)?;
    if value.is_finite()
        && value.fract() == 0.0
        && (0.0..=f64::from(u32::MAX)).contains(&value)
    {
        Ok(value as u32)
    } else {
        Err(serde::de::Error::custom("必须是非负整数"))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CrashRestartPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub condition: CrashCondition,
    #[serde(default = "default_crash_delay", deserialize_with = "deserialize_u32")]
    pub delay_seconds: u32,
    #[serde(default = "default_max_retries", deserialize_with = "deserialize_u32")]
    pub max_retries: u32,
    #[serde(default = "default_stable_window", deserialize_with = "deserialize_u32")]
    pub stable_window_seconds: u32,
}

impl Default for CrashRestartPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            condition: CrashCondition::OnFailure,
            delay_seconds: default_crash_delay(),
            max_retries: default_max_retries(),
            stable_window_seconds: default_stable_window(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AutoStartPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, deserialize_with = "deserialize_u32")]
    pub delay_seconds: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventPolicy {
    #[serde(default)]
    pub crash_restart: CrashRestartPolicy,
    #[serde(default)]
    pub auto_start: AutoStartPolicy,
}

impl EventPolicy {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=300).contains(&self.crash_restart.delay_seconds) {
            return Err("crashRestart.delaySeconds 须在 1 到 300 秒之间");
        }
        if self.crash_restart.max_retries > 20 {
            return Err("crashRestart.maxRetries 须在 0 到 20 之间");
        }
        if !(10..=3600).contains(&self.crash_restart.stable_window_seconds) {
            return Err("crashRestart.stableWindowSeconds 须在 10 到 3600 秒之间");
        }
        if self.auto_start.delay_seconds > 300 {
            return Err("autoStart.delaySeconds 须在 0 到 300 秒之间");
        }
        Ok(())
    }
}

pub const CRASH_RESTART_EVENT: &str = "crash_restart";
pub const AUTO_START_EVENT: &str = "auto_start";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    pub kind: String,
    pub at_ms: u64,
    pub outcome: String,
    pub attempt: Option<u32>,
    pub exit_code: Option<i64>,
    pub signal: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EventRuntimeState {
    #[serde(default)]
    pub crash_retries: u32,
    #[serde(default)]
    pub circuit_open: bool,
    #[serde(default)]
    pub circuit_reason: Option<String>,
    #[serde(default)]
    pub pending_restart_at_ms: Option<u64>,
    #[serde(default)]
    pub last_event: Option<EventRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrashDecision {
    Ignore,
    CircuitOpen {
        retries: u32,
        reason: String,
    },
    ScheduleRestart {
        attempt: u32,
        delay_seconds: u32,
    },
}

/// 纯判定：只依据策略、累计次数和已核实的退出运行，不做任何读写。
/// Docker 的 OOM Killed 由 Engine 单独给出，即使退出码为 0 也视为崩溃。
pub fn evaluate_crash(
    policy: &CrashRestartPolicy,
    state: &EventRuntimeState,
    run: &Run,
    oom_killed: bool,
    now_ms: u64,
) -> CrashDecision {
    if !policy.enabled {
        return CrashDecision::Ignore;
    }
    let Some(started_at_ms) = run.started_at_ms else {
        return CrashDecision::Ignore;
    };
    let exited_cleanly = run.exit_code == Some(0) && !oom_killed;
    if policy.condition == CrashCondition::OnFailure && exited_cleanly {
        return CrashDecision::Ignore;
    }
    let ran_ms = u64::try_from(
        run.exited_at_ms
            .unwrap_or_else(|| now_ms as i64)
            .saturating_sub(started_at_ms),
    )
    .unwrap_or(0);
    // 稳定运行足够久之后的退出视为新一轮故障，不继承上一轮累计次数。
    let stable = ran_ms >= u64::from(policy.stable_window_seconds) * 1000;
    let effective_retries = if stable { 0 } else { state.crash_retries };
    if policy.max_retries > 0 && effective_retries >= policy.max_retries {
        return CrashDecision::CircuitOpen {
            retries: effective_retries,
            reason: format!(
                "连续异常退出后的自动重启已达 {effective_retries} 次（上限 {} 次）；已暂停自动重启，手动启动后复位",
                policy.max_retries
            ),
        };
    }
    CrashDecision::ScheduleRestart {
        attempt: effective_retries + 1,
        delay_seconds: policy.delay_seconds,
    }
}

/// 当前墙钟毫秒，用于事件记录时间戳和待重启时间。
pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

pub(crate) fn crash_record(
    attempt: u32,
    exited: &Run,
    outcome: &str,
    message: String,
) -> EventRecord {
    EventRecord {
        kind: CRASH_RESTART_EVENT.into(),
        at_ms: now_ms(),
        outcome: outcome.into(),
        attempt: Some(attempt),
        exit_code: exited.exit_code.map(i64::from),
        signal: None,
        message,
    }
}

pub(crate) fn auto_start_record(outcome: &str, message: String) -> EventRecord {
    EventRecord {
        kind: AUTO_START_EVENT.into(),
        at_ms: now_ms(),
        outcome: outcome.into(),
        attempt: None,
        exit_code: None,
        signal: None,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Mode, State};
    use uuid::Uuid;

    fn policy() -> CrashRestartPolicy {
        CrashRestartPolicy {
            enabled: true,
            condition: CrashCondition::OnFailure,
            delay_seconds: 3,
            max_retries: 3,
            stable_window_seconds: 60,
        }
    }

    fn run(started_at_ms: u64, exited_at_ms: Option<u64>) -> Run {
        Run {
            run_id: Uuid::new_v4(),
            mode: Mode::Docker,
            state: State::Exited,
            container_id: "a".repeat(64),
            started_at: "2026-12-06T00:00:00Z".into(),
            started_at_ms: Some(started_at_ms as i64),
            exited_at_ms: exited_at_ms.map(|v| v as i64),
            exit_code: Some(0),
            error: None,
            oom_killed: false,
        }
    }

    #[test]
    fn disabled_or_unstarted_runs_are_ignored() {
        let mut disabled = policy();
        disabled.enabled = false;
        assert_eq!(
            evaluate_crash(&disabled, &Default::default(), &run(0, Some(1)), false, 1),
            CrashDecision::Ignore
        );
        let mut unstarted = run(0, Some(1));
        unstarted.started_at_ms = None;
        assert_eq!(
            evaluate_crash(&policy(), &Default::default(), &unstarted, false, 1),
            CrashDecision::Ignore
        );
    }

    #[test]
    fn on_failure_restarts_abnormal_exits_and_oom_while_clean_exits_are_ignored() {
        let clean = run(1_000, Some(2_000));
        assert_eq!(
            evaluate_crash(&policy(), &Default::default(), &clean, false, 2_000),
            CrashDecision::Ignore
        );
        // OOM Killed 即使退出码为 0 也算崩溃。
        assert_eq!(
            evaluate_crash(&policy(), &Default::default(), &clean, true, 2_000),
            CrashDecision::ScheduleRestart {
                attempt: 1,
                delay_seconds: 3
            }
        );
        let mut failed = run(1_000, Some(2_000));
        failed.exit_code = Some(3);
        assert_eq!(
            evaluate_crash(&policy(), &Default::default(), &failed, false, 2_000),
            CrashDecision::ScheduleRestart {
                attempt: 1,
                delay_seconds: 3
            }
        );
        let mut always = policy();
        always.condition = CrashCondition::Always;
        assert_eq!(
            evaluate_crash(&always, &Default::default(), &clean, false, 2_000),
            CrashDecision::ScheduleRestart {
                attempt: 1,
                delay_seconds: 3
            }
        );
    }

    #[test]
    fn stable_runs_forget_previous_retries_and_short_runs_keep_them() {
        let mut state = EventRuntimeState::default();
        state.crash_retries = 2;
        let mut failed = run(1_000, Some(2_000));
        failed.exit_code = Some(1);
        assert_eq!(
            evaluate_crash(&policy(), &state, &failed, false, 2_000),
            CrashDecision::ScheduleRestart {
                attempt: 3,
                delay_seconds: 3
            }
        );
        // 恰好达到稳定窗口即归零。
        let mut stable = run(1_000, Some(1_000 + 60_000));
        stable.exit_code = Some(1);
        assert_eq!(
            evaluate_crash(&policy(), &state, &stable, false, 0),
            CrashDecision::ScheduleRestart {
                attempt: 1,
                delay_seconds: 3
            }
        );
        // 尚无退出时间的运行按当前时间计算运行时长。
        let mut missing = run(1_000, None);
        missing.exit_code = Some(1);
        assert_eq!(
            evaluate_crash(&policy(), &state, &missing, false, 1_000 + 59_999),
            CrashDecision::ScheduleRestart {
                attempt: 3,
                delay_seconds: 3
            }
        );
    }

    #[test]
    fn circuit_opens_at_the_limit_and_zero_means_unlimited() {
        let mut state = EventRuntimeState::default();
        state.crash_retries = 3;
        let mut failed = run(1_000, Some(2_000));
        failed.exit_code = Some(1);
        let decision = evaluate_crash(&policy(), &state, &failed, false, 2_000);
        assert!(matches!(
            decision,
            CrashDecision::CircuitOpen { retries: 3, .. }
        ));
        let mut unlimited = policy();
        unlimited.max_retries = 0;
        state.crash_retries = 50;
        assert_eq!(
            evaluate_crash(&unlimited, &state, &failed, false, 2_000),
            CrashDecision::ScheduleRestart {
                attempt: 51,
                delay_seconds: 3
            }
        );
        // 已熔断的运行时状态本身不改变纯判定；是否复位由手动启动决定。
        state.crash_retries = 2;
        state.circuit_open = true;
        assert_eq!(
            evaluate_crash(&policy(), &state, &failed, false, 2_000),
            CrashDecision::ScheduleRestart {
                attempt: 3,
                delay_seconds: 3
            }
        );
    }

    #[test]
    fn policy_defaults_round_trip_and_validate_every_bound() {
        let empty: EventPolicy = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty, EventPolicy::default());
        assert!(!empty.crash_restart.enabled);
        assert_eq!(empty.crash_restart.condition, CrashCondition::OnFailure);
        assert_eq!(empty.crash_restart.delay_seconds, 3);
        assert_eq!(empty.crash_restart.max_retries, 3);
        assert_eq!(empty.crash_restart.stable_window_seconds, 60);
        assert!(!empty.auto_start.enabled);
        assert_eq!(empty.auto_start.delay_seconds, 0);
        assert!(empty.validate().is_ok());
        assert_eq!(
            serde_json::to_value(&empty).unwrap(),
            serde_json::json!({
                "crashRestart": {"enabled":false,"condition":"on_failure","delaySeconds":3,"maxRetries":3,"stableWindowSeconds":60},
                "autoStart": {"enabled":false,"delaySeconds":0}
            })
        );
        assert!(
            serde_json::from_value::<EventPolicy>(serde_json::json!({"crashRestart": {"delaySecond": 1}}))
                .is_err(),
            "未知字段必须拒绝"
        );
        for (delay, ok) in [(0, false), (1, true), (300, true), (301, false)] {
            let mut value = EventPolicy::default();
            value.crash_restart.delay_seconds = delay;
            assert_eq!(value.validate().is_ok(), ok, "delaySeconds={delay}");
        }
        for (retries, ok) in [(0, true), (20, true), (21, false)] {
            let mut value = EventPolicy::default();
            value.crash_restart.max_retries = retries;
            assert_eq!(value.validate().is_ok(), ok, "maxRetries={retries}");
        }
        for (window, ok) in [(9, false), (10, true), (3600, true), (3601, false)] {
            let mut value = EventPolicy::default();
            value.crash_restart.stable_window_seconds = window;
            assert_eq!(
                value.validate().is_ok(),
                ok,
                "stableWindowSeconds={window}"
            );
        }
        for (delay, ok) in [(0, true), (300, true), (301, false)] {
            let mut value = EventPolicy::default();
            value.auto_start.delay_seconds = delay;
            assert_eq!(value.validate().is_ok(), ok, "autoStart.delaySeconds={delay}");
        }
    }

    #[test]
    fn event_records_keep_the_shared_schema() {
        let mut failed = run(1_000, Some(2_000));
        failed.exit_code = Some(137);
        let record = crash_record(2, &failed, "restarted", "已自动重启".into());
        assert_eq!(record.kind, "crash_restart");
        assert_eq!(record.attempt, Some(2));
        assert_eq!(record.exit_code, Some(137));
        assert_eq!(record.signal, None);
        let auto = auto_start_record("skipped", "实例已在运行".into());
        assert_eq!(auto.kind, "auto_start");
        assert_eq!(auto.attempt, None);
        assert_eq!(
            serde_json::to_value(&auto).unwrap(),
            serde_json::json!({
                "kind":"auto_start","atMs":auto.at_ms,"outcome":"skipped",
                "attempt":null,"exitCode":null,"signal":null,"message":"实例已在运行"
            })
        );
    }

    #[test]
    fn policy_accepts_protobuf_struct_float_integers_and_rejects_fractions() {
        let parsed: EventPolicy = serde_json::from_value(serde_json::json!({
            "crashRestart": {
                "enabled": true,
                "condition": "on_failure",
                "delaySeconds": 1.0,
                "maxRetries": 2.0,
                "stableWindowSeconds": 60.0
            },
            "autoStart": {
                "enabled": true,
                "delaySeconds": 0.0
            }
        }))
        .expect("whole-number floats from protobuf Struct must deserialize");
        assert_eq!(parsed.crash_restart.delay_seconds, 1);
        assert_eq!(parsed.crash_restart.max_retries, 2);
        assert_eq!(parsed.crash_restart.stable_window_seconds, 60);
        assert_eq!(parsed.auto_start.delay_seconds, 0);

        for invalid in [
            serde_json::json!({"crashRestart": {"delaySeconds": 1.5}}),
            serde_json::json!({"autoStart": {"delaySeconds": -1.0}}),
        ] {
            assert!(serde_json::from_value::<EventPolicy>(invalid).is_err());
        }
    }
}
