//! Optional per-command delivery history. Never used to plan ZFS work.
use super::*;
use crate::lock::RunLock;
use crate::status::{state_path, write_json_atomic};
use chrono::{Local, NaiveDate, Utc};
use serde::Deserialize;

#[derive(Default, Serialize, Deserialize)]
struct History {
    failed: bool,
    daily: Option<NaiveDate>,
    pending: Option<Pending>,
    retry_at: i64,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    message: String,
    created: i64,
    tries: u8,
    failure: bool,
}

impl History {
    fn prepare(
        &mut self,
        hook: &WebhookConfig,
        event: DeliveryEvent,
        notice: &Notice,
        daily: Option<&Notice>,
        persist: bool,
        now: i64,
    ) -> Option<String> {
        let failure = event == DeliveryEvent::Failure;
        let recovered = self.failed && !failure && hook.events.contains(&WebhookEvent::Recovery);
        self.failed = failure;
        if self.pending.as_ref().is_some_and(|p| {
            !persist
                || (failure && !p.failure)
                || p.tries >= 8
                || now.saturating_sub(p.created) >= 86400
                || !hook.events.contains(&if p.failure {
                    WebhookEvent::Failure
                } else {
                    WebhookEvent::Recovery
                })
        }) {
            self.pending = None;
        }
        // Collapse a repeated incident to its most recent diagnostic. If the
        // host has recovered before delivery, include that in the same notice.
        let message = if failure && subscribes(hook, event) {
            Some(render(hook.kind, event, notice))
        } else if !failure && self.pending.as_ref().is_some_and(|p| p.failure) {
            None
        } else if recovered {
            let mut recovery = notice.clone();
            recovery.headline = recovery.headline.replace("succeeded", "recovered");
            Some(render(hook.kind, event, &recovery))
        } else {
            None
        };
        if let Some(message) = message {
            if persist {
                self.pending = Some(Pending {
                    message: message.clone(),
                    created: now,
                    tries: 0,
                    failure,
                });
            }
            return (self.retry_at <= now).then_some(message);
        }
        if self.retry_at > now {
            return None;
        }
        if let Some(pending) = &self.pending {
            let context = if pending.failure && !failure {
                "Delayed failure alert. The latest check succeeded."
            } else {
                "Delayed notification."
            };
            return Some(
                shorten(
                    &format!("{context}\n{}", pending.message),
                    MAX_MESSAGE_CHARACTERS,
                )
                .into_owned(),
            );
        }
        if !failure
            && hook.events.contains(&WebhookEvent::Daily)
            && self.daily != Some(Local::now().date_naive())
            && let Some(summary) = daily
        {
            self.daily = Some(Local::now().date_naive());
            return Some(render(hook.kind, event, summary));
        }
        subscribes(hook, event).then(|| render(hook.kind, event, notice))
    }
}

pub fn deliver_run(
    config: &Notifications,
    event: DeliveryEvent,
    notice: &Notice,
    environment: &Path,
    state_file: &Path,
    daily: Option<&Notice>,
) -> Result<NotificationReport> {
    let stateful = config.enabled
        && config.webhooks.iter().any(|hook| {
            hook.enabled
                && (config.persist_failures
                    || hook
                        .events
                        .iter()
                        .any(|e| matches!(e, WebhookEvent::Recovery | WebhookEvent::Daily)))
        });
    if !stateful {
        return deliver_with_environment_file(config, event, notice, environment);
    }
    // Delivery follows the ZFS lock. Failure to acquire the separate history
    // lock must never suppress a new incident.
    let _lock = match RunLock::acquire(&state_path(state_file, "lock")) {
        Ok(lock) => lock,
        Err(err) => {
            eprintln!("NOTIFICATION WARNING: history unavailable: {err:#}");
            return deliver_with_environment_file(config, event, notice, environment);
        }
    };
    let mut history: BTreeMap<String, History> = match fs::read(state_file) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            eprintln!("NOTIFICATION WARNING: invalid delivery history: {err}");
            BTreeMap::new()
        }),
        Err(err) if err.kind() == ErrorKind::NotFound => BTreeMap::new(),
        Err(err) => {
            eprintln!("NOTIFICATION WARNING: history unavailable: {err}");
            return deliver_with_environment_file(config, event, notice, environment);
        }
    };
    let now = Utc::now().timestamp();
    let mut selected = Vec::new();
    let mut next = BTreeMap::new();
    let mut daily_targets = std::collections::BTreeSet::new();
    for hook in config.webhooks.iter().filter(|hook| hook.enabled) {
        let key = format!("{}:{}", hook.kind, hook.name);
        let mut state = history.remove(&key).unwrap_or_default();
        let prior = state.daily;
        if let Some(message) =
            state.prepare(hook, event, notice, daily, config.persist_failures, now)
        {
            selected.push((hook, message));
        }
        if state.daily != prior {
            daily_targets.insert(key.clone());
        }
        next.insert(key, state);
    }
    let needs_file = selected.iter().any(|(hook, _)| {
        hook.url_env
            .as_ref()
            .is_some_and(|key| env::var_os(key).is_none())
    });
    let file = if needs_file {
        load_environment_file(environment)
    } else {
        Ok(WebhookEnvironment::new())
    };
    let report = send_messages(config, TransportPolicy::HttpsOnly, file.as_ref(), selected)?;
    for result in &report.deliveries {
        let key = format!("{}:{}", result.kind, result.target);
        let state = next.get_mut(&key).unwrap();
        if result.error.is_none() {
            state.pending = None;
            state.retry_at = 0;
        } else {
            if let Some(pending) = &mut state.pending {
                pending.tries += 1;
            }
            if daily_targets.contains(&key) {
                state.daily = None;
            }
            if let Some(delay) = result.retry_after {
                state.retry_at = Utc::now()
                    .timestamp()
                    .saturating_add(delay.as_secs_f64().ceil() as i64)
                    .saturating_add(1);
            }
        }
    }
    write_json_atomic(state_file, &next)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> WebhookConfig {
        WebhookConfig {
            name: "ops".into(),
            kind: WebhookKind::Discord,
            enabled: true,
            url: None,
            url_env: Some("ZSNAP_UNSET_TEST_QUEUE_8934C".into()),
            events: vec![
                WebhookEvent::Failure,
                WebhookEvent::Recovery,
                WebhookEvent::Daily,
            ],
        }
    }

    #[test]
    fn daily_and_recovery_are_edge_triggered() {
        let mut state = History::default();
        let hook = fixture();
        let notice = Notice {
            headline: "run succeeded".into(),
            ..Notice::default()
        };
        let daily = Notice {
            headline: "daily report".into(),
            ..Notice::default()
        };
        let success = DeliveryEvent::Success;
        assert!(
            state
                .prepare(&hook, success, &notice, Some(&daily), false, 0)
                .unwrap()
                .contains("daily report")
        );
        assert!(
            state
                .prepare(&hook, success, &notice, Some(&daily), false, 1)
                .is_none()
        );
        state.prepare(&hook, DeliveryEvent::Failure, &notice, None, false, 2);
        assert!(
            state
                .prepare(&hook, success, &notice, Some(&daily), false, 3)
                .unwrap()
                .contains("recovered")
        );
        assert!(
            state
                .prepare(&hook, success, &notice, Some(&daily), false, 4)
                .is_none()
        );
    }

    #[test]
    fn a_new_failure_cancels_an_undelivered_recovery() {
        let mut state = History::default();
        let mut hook = fixture();
        hook.events = vec![WebhookEvent::Recovery];
        let notice = Notice::default();
        state.prepare(&hook, DeliveryEvent::Failure, &notice, None, true, 0);
        assert!(
            state
                .prepare(&hook, DeliveryEvent::Success, &notice, None, true, 1)
                .is_some()
        );
        assert!(state.pending.is_some());
        assert!(
            state
                .prepare(&hook, DeliveryEvent::Failure, &notice, None, true, 2)
                .is_none()
        );
        assert!(state.pending.is_none());
    }

    #[test]
    fn failure_replay_survives_reload_is_rate_limited_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let env = dir.path().join("webhooks.env");
        let cfg = Notifications {
            persist_failures: true,
            webhooks: vec![fixture()],
            ..Notifications::default()
        };
        let notice = Notice {
            headline: "failed".into(),
            ..Notice::default()
        };
        let report = deliver_run(&cfg, DeliveryEvent::Failure, &notice, &env, &path, None).unwrap();
        assert_eq!(report.failed(), 1);
        let mut history: BTreeMap<String, History> =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let state = history.get_mut("discord:ops").unwrap();
        let created = state.pending.as_ref().unwrap().created;
        state.retry_at = created + 30;
        let success = DeliveryEvent::Success;
        assert!(
            state
                .prepare(&fixture(), success, &notice, None, true, created + 5)
                .is_none()
        );
        let delayed = state
            .prepare(&fixture(), success, &notice, None, true, created + 30)
            .unwrap();
        assert!(delayed.contains("Delayed failure alert"));
        assert!(
            state
                .prepare(&fixture(), success, &notice, None, true, created + 86400)
                .is_none()
        );
        assert!(state.pending.is_none());
    }
}
